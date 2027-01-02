//! Incremental horizontal-strip PDF preview renderer built on `hayro`.
//!
//! Full PDF rasterization through WinRT has a ~12–16 ms fixed cost per
//! `RenderPage` call even for a 1×1 region. Parsing with `hayro` (~0.1 ms) and
//! re-rendering only the horizontal strips whose content-stream operations
//! changed (~0.5–1.2 ms for a single typed line) keeps live BloodTex previews
//! fully compiled while avoiding redundant CPU rasterization and GPU uploads.

#[cfg(test)]
use super::RasterizedPage;
use super::{PageRequest, PageSize, RetainedPdf};
use crate::asset_image;
use gpui::RenderImage;
use hayro::{
    RenderCache, RenderSettings,
    hayro_interpret::{
        BlendMode as HayroBlendMode, ClipPath as HayroClipPath, Context as HayroContext,
        Device as HayroDevice, DrawMode, DrawProps, Image as HayroImage, ImageDrawProps,
        InterpreterCache, InterpreterSettings, Paint as HayroPaint, SoftMask,
        font::{Glyph, GlyphRun, HintingCache},
        hayro_cmap::WritingMode,
        interpret,
        util::{RectExt, TransformExt},
    },
    hayro_syntax::content::TypedIter,
    kurbo::{Affine, BezPath, Rect, Shape},
    render_into,
    vello_cpu::{
        Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit,
        color::palette::css::{TRANSPARENT, WHITE},
    },
};
use hayro_syntax::{
    Pdf,
    object::{Array, Dict, MaybeRef, ObjRef, Object, Stream},
    page::Page,
};
use image::RgbaImage;
use std::{cell::RefCell, collections::HashSet, io, ops::Range, sync::Arc};

/// Height of each horizontal strip in device pixels. 64 px covers a typical
/// typeset line with margin in one strip (~0.6–1.1 ms to rasterize, ~230 KB
/// GPU upload at 900 px wide) while keeping a full-page reflow parallelizable.
pub(super) const STRIP_HEIGHT_PX: u32 = 64;

/// 1-pixel edge-clamped border added around each strip texture so GPUI's
/// zero-padded DirectX sprite atlas with linear filtering and wrap addressing
/// never bleeds unallocated `(0, 0, 0, 0)` atlas texels into strip seams when
/// a strip is scaled up or snapped on screen.
pub(super) const STRIP_PAD_PX: u32 = 1;

const MAX_LIVE_PDF_BYTES: usize = 64 * 1024 * 1024;
const MAX_CONTENT_STREAM_BYTES: usize = 1024 * 1024;
const MAX_RESOURCE_NODES: usize = 512;
const MAX_RESOURCE_DEPTH: usize = 24;

struct WorkerScratch {
    resources: Resources,
    context: RenderContext,
    pixmap: Pixmap,
    /// Reusable BGRA scratch row buffer for zero-alloc [`CachedFastText`] blits.
    fast_bgra: Vec<u8>,
}

impl WorkerScratch {
    fn new() -> Self {
        Self {
            resources: Resources::new(),
            context: RenderContext::new(1, 1),
            pixmap: Pixmap::new(1, 1),
            fast_bgra: Vec::new(),
        }
    }
}

thread_local! {
    static WORKER_SCRATCH: RefCell<Option<WorkerScratch>> = const { RefCell::new(None) };
}

fn with_worker_scratch<R>(f: impl FnOnce(&mut WorkerScratch) -> R) -> R {
    WORKER_SCRATCH.with(|slot| {
        let mut borrow = slot.borrow_mut();
        let scratch = borrow.get_or_insert_with(WorkerScratch::new);
        f(scratch)
    })
}

/// Tight 1-channel coverage sprite pre-rasterized through `hayro` itself
/// (matching `glyph_caching: true` / `ab_glyph_rasterizer` bit-for-bit).
#[derive(Clone)]
struct GlyphSprite {
    /// Pixel offset relative to `(ix, iy)` anchor.
    ox: i32,
    oy: i32,
    w: u16,
    h: u16,
    /// Coverage alpha bytes (`len == w * h`).
    alpha: Vec<u8>,
}

struct CachedAsciiSprite {
    advance_x: f64,
    local_transform: Affine,
    /// One sprite per 1/4-pixel horizontal subpixel bucket (`0..4`).
    subpixels: [Option<GlyphSprite>; 4],
}

/// Pre-rasterized 4-subpixel glyph atlas for a single-line [`MiniTemplate`].
///
/// Keystrokes on the cached line bypass `splice_mini_template`, `Pdf::new`,
/// `RenderCache::new`, font parsing, glyph outlining, hinting, *and*
/// `vello_cpu` rasterization—copying only cached BGRA layers and stamping
/// tight 1-channel glyph coverage masks directly into the patch buffer.
struct CachedFastText {
    /// Pre-rendered BGRA background layer (`width * patch_h * 4`) when
    /// `static_before` is non-empty and `bg_band` is `None`.
    static_before_bgra: Option<Vec<u8>>,
    /// Pre-rendered premultiplied BGRA foreground layer (`width * patch_h * 4`)
    /// when `static_after` is non-empty.
    static_after_bgra: Option<Vec<u8>>,
    /// Opaque RGB color `[r, g, b]` of the edited text run.
    color_rgb: [u8; 3],
    edited_transform: Affine,
    /// Indexed by `(byte - 0x20)` for printable ASCII `0x20..=0x7E`
    /// (excluding `(`, `)`, `\`, which `is_safe_pdf_literal` rejects).
    glyphs: Box<[Option<CachedAsciiSprite>; 95]>,
}

/// One horizontal bitmap tile covering pixel rows `[y_px, y_px + height_px)`.
///
/// `image` stores a `(pixel_width + 2 * STRIP_PAD_PX) x (height_px + 2 * STRIP_PAD_PX)`
/// BGRA bitmap whose outer ring duplicates the nearest inner edge pixel.
#[derive(Clone)]
pub(super) struct PageStrip {
    pub(super) y_px: u32,
    pub(super) height_px: u32,
    pub(super) image: Arc<RenderImage>,
}

/// Reusable ~3 KB single-line mini-PDF template cached on [`IncrementalPage`]
/// so consecutive delta keystrokes skip parsing the full PDF, skip resource
/// diffing, and skip re-decoding any background images touching the line.
#[derive(Clone)]
pub(super) struct MiniTemplate {
    content_obj_id: usize,
    old_str_start: usize,
    old_str_len: usize,
    /// Length of the literal that `suffix`'s baked `xref`/`startxref` offsets match.
    template_str_len: usize,
    base_transform: Affine,
    py0: u32,
    py1: u32,
    /// Bytes of the ~3 KB mini-PDF before and after the editable literal text.
    prefix: Arc<[u8]>,
    suffix: Arc<[u8]>,
    /// Fixed 10-char right-aligned `/Length` value slot inside `prefix`.
    len_pos: usize,
    /// Stream length corresponding to an empty `()` literal.
    base_stream_len: usize,
    /// Content stream object id inside the mini-PDF (always `4`).
    mini_obj_id: usize,
    /// Optional cached background band for `[py0, py1)` when an image XObject
    /// sits strictly *behind* the edited text op (e.g. `/Im1` at y=513.00).
    /// `None` means the band has pure-text/white background.
    bg_band: Option<Arc<Vec<u8>>>,
    /// Optional pre-parsed glyph outline cache for zero-PDF-parse delta renders.
    fast_text: Option<Arc<CachedFastText>>,
}

/// Cached tiled representation of a single live-preview PDF page.
#[derive(Clone)]
pub(super) struct IncrementalPage {
    pub(super) generation: u64,
    pub(super) current: u32,
    pub(super) width: f32,
    pub(super) height: f32,
    pub(super) pixel_width: u32,
    pub(super) pixel_height: u32,
    pub(super) strips: Vec<PageStrip>,
    /// Retained PDF bytes this page was last rendered from, used to verify
    /// resource equality and diff content streams on the next edit.
    pub(super) source: Arc<Vec<u8>>,
    sizes: Arc<[PageSize]>,
    pub(super) mini_template: Option<Arc<MiniTemplate>>,
}

impl IncrementalPage {
    pub(super) fn matches_request(&self, request: PageRequest) -> bool {
        self.sizes.get(self.current as usize).is_some_and(|size| {
            refract_native::pdf_raster::page_layout(size.width, size.height, request).is_ok_and(
                |layout| {
                    self.pixel_width == layout.pixel_width
                        && self.pixel_height == layout.pixel_height
                        && self.width == layout.width
                        && self.height == layout.height
                },
            )
        })
    }

    pub(super) fn try_cached_delta(
        &self,
        bytes: Arc<Vec<u8>>,
        hint: &refract_native::tex::PdfDeltaHint,
    ) -> Option<IncrementalUpdate> {
        let tpl = self.mini_template.as_ref()?;
        if tpl.content_obj_id != hint.content_obj_id
            || tpl.old_str_start != hint.str_start
            || tpl.old_str_len != hint.old_len
        {
            return None;
        }
        apply_delta_sync(
            self,
            &self.sizes,
            bytes,
            hint,
            self.generation.wrapping_add(1),
        )
    }
}

/// Snapshot captured on the UI thread before dispatching an incremental live
/// update to a background thread.
pub(super) struct LiveSnapshot {
    pub(super) page_index: u32,
    pub(super) request: PageRequest,
    pub(super) previous: Option<IncrementalPage>,
}

/// Result returned to the UI thread after a single incremental live update.
pub(super) struct IncrementalUpdate {
    pub(super) document: Arc<RetainedPdf>,
    pub(super) sizes: Vec<PageSize>,
    pub(super) page: IncrementalPage,
    pub(super) replaced_images: Vec<Arc<RenderImage>>,
    #[cfg(test)]
    pub(super) dirty_strips: usize,
    #[cfg(test)]
    pub(super) reused_strips: usize,
}

/// Render a single page incrementally from `document`, reusing unchanged
/// horizontal strips from `snapshot.previous` whenever safe.
///
/// Returns `Ok(None)` if the document should fall back to the platform
/// renderer (e.g., file-backed, encrypted, oversized, or unsupported PDF).
pub(super) fn update_live_document(
    document: Arc<RetainedPdf>,
    snapshot: LiveSnapshot,
    next_generation: u64,
) -> io::Result<Option<IncrementalUpdate>> {
    let new_bytes = match document.as_ref() {
        RetainedPdf::Bytes(bytes) => bytes.clone(),
        _ => return Ok(None),
    };
    if new_bytes.len() > MAX_LIVE_PDF_BYTES {
        return Ok(None);
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // A verified D frame only changes one literal. Reuse the page tree
        // when the exact base and the current viewport still match.
        if let Some(prev) = snapshot.previous.as_ref()
            && prev.current == snapshot.page_index
            && let Some(hint) = refract_native::tex::preview_delta(&new_bytes)
            && prev.matches_request(snapshot.request)
            && let Some(update) =
                apply_delta_sync(prev, &prev.sizes, new_bytes.clone(), &hint, next_generation)
        {
            return Some(update);
        }
        let new_pdf = Pdf::new(new_bytes.clone()).ok()?;
        let pages = new_pdf.pages();
        if pages.is_empty() {
            return None;
        }
        let sizes: Vec<PageSize> = pages
            .iter()
            .map(|p| {
                let (w, h) = p.render_dimensions();
                PageSize {
                    width: f64::from(w),
                    height: f64::from(h),
                }
            })
            .collect();
        let count = u32::try_from(pages.len()).ok()?;
        let current = snapshot.page_index.min(count - 1);
        let new_page = &pages[current as usize];
        let (pw, ph) = new_page.render_dimensions();
        let layout =
            refract_native::pdf_raster::page_layout(f64::from(pw), f64::from(ph), snapshot.request)
                .ok()?;
        if layout.pixel_width > u16::MAX as u32 || layout.pixel_height > u16::MAX as u32 {
            return None;
        }
        let strip_ranges = compute_strip_ranges(layout.pixel_height);
        let mut replaced_images = Vec::new();
        let mut dirty_mask = vec![true; strip_ranges.len()];
        let mut prev_strips: Option<&[PageStrip]> = None;

        let mut patch_span: Option<(u32, u32)> = None;
        let mut mini_patch: Option<MiniPatch> = None;
        if let Some(prev) = snapshot.previous.as_ref()
            && prev.current == current
            && prev.pixel_width == layout.pixel_width
            && prev.pixel_height == layout.pixel_height
            && (prev.width - layout.width).abs() < 0.01
            && (prev.height - layout.height).abs() < 0.01
            && prev.strips.len() == strip_ranges.len()
        {
            if Arc::ptr_eq(&prev.source, &new_bytes) {
                dirty_mask.fill(false);
                prev_strips = Some(&prev.strips);
            } else if let Ok(old_pdf) = Pdf::new(prev.source.clone())
                && let Some(old_page) = old_pdf.pages().get(current as usize)
                && can_diff_pages(&old_pdf, old_page, &new_pdf, new_page)
            {
                let transform = Affine::scale(f64::from(layout.pixel_width) / f64::from(pw))
                    * new_page.initial_transform(true).to_kurbo();
                match compute_dirty_strips(
                    &new_pdf,
                    old_page,
                    new_page,
                    transform,
                    &strip_ranges,
                    layout.pixel_height,
                ) {
                    DirtyStrips::Mask(mask, span, patch) => {
                        dirty_mask = mask;
                        patch_span = span;
                        mini_patch = patch;
                        prev_strips = Some(&prev.strips);
                    }
                    DirtyStrips::All => {}
                }
            }
        }
        let dirty_indices: Vec<usize> = dirty_mask
            .iter()
            .enumerate()
            .filter_map(|(idx, &dirty)| dirty.then_some(idx))
            .collect();

        let rendered: Vec<(usize, Arc<RenderImage>, bool)> = if let (Some(prev), Some((py0, py1))) =
            (prev_strips, patch_span)
            && !dirty_indices.is_empty()
            && py1 > py0
            && py1 - py0 <= 256
        {
            // Fast path for localized text edits: interpret and rasterize only
            // the tight dirty pixel band ONCE (using a single-line mini-PDF
            // when no images/paths overlap the band), then patch strips.
            let interp = InterpreterSettings::default();
            let settings = RenderSettings::default();
            let base_transform = Affine::scale(f64::from(layout.pixel_width) / f64::from(pw))
                * new_page.initial_transform(true).to_kurbo();
            let patch_h = py1 - py0;
            let mini_bgra = mini_patch.as_ref().and_then(|patch| {
                let (mini_bytes, _) = build_mini_pdf(&new_pdf, new_page, patch)?;
                let mini_pdf = Pdf::new(mini_bytes).ok()?;
                let mini_page = mini_pdf.pages().first()?;
                let mini_cache = RenderCache::new();
                Some(with_worker_scratch(|scratch| {
                    render_strip_bgra(
                        mini_page,
                        &mini_cache,
                        &interp,
                        &settings,
                        scratch,
                        base_transform,
                        layout.pixel_width as u16,
                        py0,
                        patch_h as u16,
                    )
                }))
            });
            let patch_bgra = mini_bgra.unwrap_or_else(|| {
                let cache = RenderCache::new();
                with_worker_scratch(|scratch| {
                    render_strip_bgra(
                        new_page,
                        &cache,
                        &interp,
                        &settings,
                        scratch,
                        base_transform,
                        layout.pixel_width as u16,
                        py0,
                        patch_h as u16,
                    )
                })
            });
            let mut out = Vec::with_capacity(dirty_indices.len());
            for &idx in &dirty_indices {
                let (sy, sh) = strip_ranges[idx];
                let ov0 = sy.max(py0);
                let ov1 = (sy + sh).min(py1);
                if ov1 <= ov0 {
                    out.push((idx, prev[idx].image.clone(), false));
                    continue;
                }
                let old_bytes = prev[idx].image.as_bytes(0)?;
                let Some(updated) = patch_padded_strip(
                    old_bytes,
                    layout.pixel_width,
                    sh,
                    ov0 - sy,
                    &patch_bgra,
                    ov0 - py0,
                    ov1 - ov0,
                ) else {
                    out.push((idx, prev[idx].image.clone(), false));
                    continue;
                };
                let buffer = RgbaImage::from_raw(
                    layout.pixel_width + 2 * STRIP_PAD_PX,
                    sh + 2 * STRIP_PAD_PX,
                    updated,
                )?;
                out.push((idx, asset_image::frame_image_bgra(buffer), true));
            }
            out
        } else if dirty_indices.len() >= 3
            && std::thread::available_parallelism().is_ok_and(|n| n.get() >= 2)
        {
            render_strips_parallel(
                &new_bytes,
                current as usize,
                &dirty_indices,
                &strip_ranges,
                layout.pixel_width,
                layout.pixel_height,
                pw,
                ph,
            )?
            .into_iter()
            .map(|(idx, img)| (idx, img, true))
            .collect()
        } else {
            let cache = RenderCache::new();
            let interp = InterpreterSettings::default();
            let settings = RenderSettings::default();
            let base_transform = Affine::scale(f64::from(layout.pixel_width) / f64::from(pw))
                * new_page.initial_transform(true).to_kurbo();
            let mut out = Vec::with_capacity(dirty_indices.len());
            with_worker_scratch(|scratch| {
                for &idx in &dirty_indices {
                    let (y_px, h_px) = strip_ranges[idx];
                    let bgra = render_strip_bgra(
                        new_page,
                        &cache,
                        &interp,
                        &settings,
                        scratch,
                        base_transform,
                        layout.pixel_width as u16,
                        y_px,
                        h_px as u16,
                    );
                    if let Some(prev) = prev_strips.and_then(|s| s.get(idx))
                        && prev.image.as_bytes(0).is_some_and(|bytes| {
                            strip_inner_eq(bytes, layout.pixel_width, h_px, &bgra)
                        })
                    {
                        out.push((idx, prev.image.clone(), false));
                        continue;
                    }
                    out.push((
                        idx,
                        frame_padded_strip(&bgra, layout.pixel_width, h_px)?,
                        true,
                    ));
                }
                Some(out)
            })?
        };

        let mut rendered_iter = rendered.into_iter().peekable();
        let mut strips = Vec::with_capacity(strip_ranges.len());
        let mut dirty_count = 0usize;
        let mut reused_count = 0usize;
        for (idx, &(y_px, h_px)) in strip_ranges.iter().enumerate() {
            if let Some((_, image, changed)) = rendered_iter.next_if(|(r_idx, _, _)| *r_idx == idx)
            {
                if !changed && let Some(prev) = prev_strips.and_then(|s| s.get(idx)) {
                    strips.push(prev.clone());
                    reused_count += 1;
                } else {
                    if let Some(prev) = prev_strips.and_then(|s| s.get(idx)) {
                        replaced_images.push(prev.image.clone());
                    }
                    strips.push(PageStrip {
                        y_px,
                        height_px: h_px,
                        image,
                    });
                    dirty_count += 1;
                }
            } else {
                let prev = prev_strips.and_then(|s| s.get(idx))?;
                strips.push(prev.clone());
                reused_count += 1;
            }
        }
        let _ = (dirty_count, reused_count);

        Some(IncrementalUpdate {
            document,
            page: IncrementalPage {
                sizes: Arc::from(sizes.as_slice()),
                generation: next_generation,
                current,
                width: layout.width,
                height: layout.height,
                pixel_width: layout.pixel_width,
                pixel_height: layout.pixel_height,
                strips,
                source: new_bytes.clone(),
                mini_template: None,
            },
            sizes,
            replaced_images,
            #[cfg(test)]
            dirty_strips: dirty_count,
            #[cfg(test)]
            reused_strips: reused_count,
        })
    }));
    Ok(result.ok().flatten())
}

/// Update for a verified single-string `D` delta
/// frame from BloodTex.
///
/// On template hit,
/// splices the new literal directly into the cached ~3 KB mini-PDF, rasterizes
/// only `[py0, py1)` with `hayro`, composites over `bg_band` if present, and
/// patches the affected strip(s) without parsing either full PDF.
///
/// On first edit to a line (template miss), builds and caches the template
/// once (including `bg_band` if an image XObject sits strictly behind the
/// edited text op). Returns `None` on any unsupported case so the caller falls
/// back cleanly to the normal incremental or full path.
pub(super) fn apply_delta_sync(
    prev: &IncrementalPage,
    sizes: &[PageSize],
    new_bytes: Arc<Vec<u8>>,
    hint: &refract_native::tex::PdfDeltaHint,
    next_generation: u64,
) -> Option<IncrementalUpdate> {
    if !Arc::ptr_eq(&prev.source, &hint.prev_pdf) || !is_safe_pdf_literal(&hint.new_bytes) {
        return None;
    }
    let end = hint.str_start.checked_add(hint.new_bytes.len())?;
    if new_bytes.get(hint.str_start.checked_sub(1)?) != Some(&b'(')
        || new_bytes.get(hint.str_start..end)? != hint.new_bytes
        || !new_bytes.get(end..)?.starts_with(b") Tj")
    {
        return None;
    }
    let strip_ranges = compute_strip_ranges(prev.pixel_height);
    if prev.strips.len() != strip_ranges.len() {
        return None;
    }
    let tpl = if let Some(existing) = prev.mini_template.as_ref()
        && existing.content_obj_id == hint.content_obj_id
        && existing.old_str_start == hint.str_start
        && existing.old_str_len == hint.old_len
    {
        existing.clone()
    } else {
        build_delta_mini_template(prev, &new_bytes, hint)?
    };
    let patch_h = tpl.py1.checked_sub(tpl.py0)?;
    if patch_h == 0 || patch_h > 256 {
        return None;
    }
    let width = prev.pixel_width;
    let opaque_white = tpl.bg_band.is_none();
    let patch_result = with_worker_scratch(|scratch| {
        let bg = tpl.bg_band.as_deref();
        let used_fast = tpl.fast_text.as_deref().is_some_and(|ft| {
            render_fast_sprites_into_scratch(
                ft,
                &hint.new_bytes,
                bg.map(Vec::as_slice),
                &mut scratch.fast_bgra,
                width,
                tpl.py0,
                patch_h,
            )
        });
        let (rgba_fallback, direct_bgra) = if used_fast {
            (None, Some(scratch.fast_bgra.as_slice()))
        } else {
            let mini_bytes = splice_mini_template(&tpl, &hint.new_bytes)?;
            let mini_pdf = Pdf::new(mini_bytes).ok()?;
            let mini_page = mini_pdf.pages().first()?;
            let interp = InterpreterSettings::default();
            let settings = RenderSettings::default();
            let mini_cache = RenderCache::new();
            render_strip_into_scratch(
                mini_page,
                &mini_cache,
                &interp,
                &settings,
                scratch,
                tpl.base_transform,
                width as u16,
                tpl.py0,
                patch_h as u16,
                opaque_white,
            );
            let rgba = scratch.pixmap.data_as_u8_slice();
            if let Some(bg) = bg
                && bg.len() != rgba.len()
            {
                return None;
            }
            (Some(rgba), None)
        };
        let mut strips = prev.strips.clone();
        let mut replaced_images = Vec::new();
        let mut dirty_count = 0usize;
        let mut reused_count = 0usize;
        for (idx, &(sy, sh)) in strip_ranges.iter().enumerate() {
            let ov0 = sy.max(tpl.py0);
            let ov1 = (sy + sh).min(tpl.py1);
            if ov1 <= ov0 {
                reused_count += 1;
                continue;
            }
            let old_bytes = prev.strips[idx].image.as_bytes(0)?;
            let updated = if let Some(bgra) = direct_bgra {
                patch_padded_strip(
                    old_bytes,
                    width,
                    sh,
                    ov0 - sy,
                    bgra,
                    ov0 - tpl.py0,
                    ov1 - ov0,
                )
            } else if let (Some(rgba), Some(bg)) = (rgba_fallback, bg) {
                patch_padded_strip_rgba_over_bg(
                    old_bytes,
                    width,
                    sh,
                    ov0 - sy,
                    rgba,
                    bg,
                    ov0 - tpl.py0,
                    ov1 - ov0,
                )
            } else {
                patch_padded_strip_from_rgba(
                    old_bytes,
                    width,
                    sh,
                    ov0 - sy,
                    rgba_fallback?,
                    ov0 - tpl.py0,
                    ov1 - ov0,
                )
            };
            let Some(updated) = updated else {
                reused_count += 1;
                continue;
            };
            let buffer =
                RgbaImage::from_raw(width + 2 * STRIP_PAD_PX, sh + 2 * STRIP_PAD_PX, updated)?;
            replaced_images.push(prev.strips[idx].image.clone());
            strips[idx] = PageStrip {
                y_px: prev.strips[idx].y_px,
                height_px: prev.strips[idx].height_px,
                image: asset_image::frame_image_bgra(buffer),
            };
            dirty_count += 1;
        }
        Some((strips, replaced_images, dirty_count, reused_count))
    })?;
    let (strips, replaced_images, dirty_count, reused_count) = patch_result;
    let _ = (dirty_count, reused_count);
    let mut next_tpl = (*tpl).clone();
    next_tpl.old_str_len = hint.new_bytes.len();
    Some(IncrementalUpdate {
        document: Arc::new(RetainedPdf::Bytes(new_bytes.clone())),
        sizes: sizes.to_vec(),
        page: IncrementalPage {
            generation: next_generation,
            sizes: prev.sizes.clone(),
            current: prev.current,
            width: prev.width,
            height: prev.height,
            pixel_width: prev.pixel_width,
            pixel_height: prev.pixel_height,
            strips,
            source: new_bytes,
            mini_template: Some(Arc::new(next_tpl)),
        },
        replaced_images,
        #[cfg(test)]
        dirty_strips: dirty_count,
        #[cfg(test)]
        reused_strips: reused_count,
    })
}

fn is_safe_pdf_literal(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes.len() <= 256
        && bytes
            .iter()
            .all(|&b| (b' '..=b'~').contains(&b) && !matches!(b, b'(' | b')' | b'\\'))
}

fn splice_mini_template(tpl: &MiniTemplate, new_bytes: &[u8]) -> Option<Arc<Vec<u8>>> {
    let mut out = Vec::with_capacity(tpl.prefix.len() + new_bytes.len() + tpl.suffix.len());
    out.extend_from_slice(&tpl.prefix);
    out.extend_from_slice(new_bytes);
    out.extend_from_slice(&tpl.suffix);
    let stream_len = tpl.base_stream_len + new_bytes.len();
    let len_str = stream_len.to_string();
    if len_str.len() > 10 || tpl.len_pos + 10 > out.len() {
        return None;
    }
    out[tpl.len_pos..tpl.len_pos + 10].fill(b' ');
    let start_digits = tpl.len_pos + 10 - len_str.len();
    out[start_digits..tpl.len_pos + 10].copy_from_slice(len_str.as_bytes());
    let delta: i64 = new_bytes.len() as i64 - tpl.template_str_len as i64;
    if delta != 0 {
        let sx_search = out.len().saturating_sub(128);
        let sx_pos = out[sx_search..]
            .windows(10)
            .position(|w| w == b"startxref\n")
            .map(|o| sx_search + o + 10)?;
        let sx_end = out[sx_pos..]
            .windows(6)
            .position(|w| w == b"\n%%EOF")
            .map(|o| sx_pos + o)?;
        let old_xref = std::str::from_utf8(&out[sx_pos..sx_end])
            .ok()?
            .parse::<i64>()
            .ok()?;
        let new_xref = usize::try_from(old_xref + delta).ok()?;
        if out.get(new_xref..new_xref + 7) != Some(b"xref\n0 ") {
            return None;
        }
        let count_end = out[new_xref + 7..].iter().position(|&b| b == b'\n')? + new_xref + 7;
        let obj_count = std::str::from_utf8(&out[new_xref + 7..count_end])
            .ok()?
            .parse::<usize>()
            .ok()?;
        let entries_start = count_end + 1;
        for obj in (tpl.mini_obj_id + 1)..obj_count {
            let off_pos = entries_start + obj * 20;
            if off_pos + 10 > out.len() {
                return None;
            }
            let old_off = std::str::from_utf8(&out[off_pos..off_pos + 10])
                .ok()?
                .parse::<i64>()
                .ok()?;
            let mut v = usize::try_from(old_off + delta).ok()?;
            for p in (off_pos..off_pos + 10).rev() {
                out[p] = b'0' + (v % 10) as u8;
                v /= 10;
            }
        }
        let new_sx_str = new_xref.to_string();
        if new_sx_str.len() == sx_end - sx_pos {
            out[sx_pos..sx_end].copy_from_slice(new_sx_str.as_bytes());
        } else {
            out.splice(sx_pos..sx_end, new_sx_str.bytes());
        }
    }
    Some(Arc::new(out))
}

fn build_delta_mini_template(
    prev: &IncrementalPage,
    new_bytes: &Arc<Vec<u8>>,
    hint: &refract_native::tex::PdfDeltaHint,
) -> Option<Arc<MiniTemplate>> {
    let old_pdf = Pdf::new(hint.prev_pdf.clone()).ok()?;
    let new_pdf = Pdf::new(new_bytes.clone()).ok()?;
    let old_page = old_pdf.pages().get(prev.current as usize)?;
    let new_page = new_pdf.pages().get(prev.current as usize)?;
    // Verify the edited content stream object belongs to the currently displayed page.
    let contents_ref = new_page.raw().get_raw::<Object<'_>>(b"Contents")?;
    let MaybeRef::Ref(obj_ref) = contents_ref else {
        return None;
    };
    if obj_ref.obj_number as usize != hint.content_obj_id {
        return None;
    }
    let (pw, _ph) = new_page.render_dimensions();
    let base_transform = Affine::scale(f64::from(prev.pixel_width) / f64::from(pw))
        * new_page.initial_transform(true).to_kurbo();
    let old_bytes = old_page.page_stream()?;
    let new_stream = new_page.page_stream()?;
    if old_bytes.len() > MAX_CONTENT_STREAM_BYTES || new_stream.len() > MAX_CONTENT_STREAM_BYTES {
        return None;
    }
    let old_stmts = split_content_statements(old_bytes)?;
    let new_stmts = split_content_statements(new_stream)?;
    if old_stmts.len() != new_stmts.len() {
        return None;
    }
    let mut prefix = 0usize;
    while prefix < old_stmts.len() && old_stmts[prefix].raw == new_stmts[prefix].raw {
        prefix += 1;
    }
    let mut suffix = 0usize;
    let max_suffix = old_stmts.len() - prefix;
    while suffix < max_suffix
        && old_stmts[old_stmts.len() - 1 - suffix].raw
            == new_stmts[new_stmts.len() - 1 - suffix].raw
    {
        suffix += 1;
    }
    if prefix + suffix + 1 != new_stmts.len() || new_stmts[prefix].op != b"Tj" {
        return None;
    }
    let mut dirty_ranges = Vec::new();
    let (old_end, old_stack) = trace_dirty_range(
        &old_stmts,
        prefix,
        prefix + 1,
        base_transform,
        &mut dirty_ranges,
    )?;
    let (new_end, new_stack) = trace_dirty_range(
        &new_stmts,
        prefix,
        prefix + 1,
        base_transform,
        &mut dirty_ranges,
    )?;
    if old_end != new_end || old_stack != new_stack {
        return None;
    }
    let max_y = prev.pixel_height as f64;
    let mut py0 = prev.pixel_height;
    let mut py1 = 0u32;
    for (y0, y1) in dirty_ranges {
        let min_px = y0.min(y1).floor().max(0.0);
        let max_px = y0.max(y1).ceil().min(max_y);
        if max_px > min_px {
            py0 = py0.min(min_px as u32);
            py1 = py1.max(max_px as u32);
        }
    }
    if py1 <= py0 || py1 - py0 > 256 {
        return None;
    }
    // Check if an image XObject sits strictly before the edited text op in `[py0, py1)`.
    let resources = new_page
        .raw()
        .get::<Dict<'_>>(b"Resources")
        .or_else(|| inherited_dict(&new_pdf, new_page.raw(), b"Resources"));
    let xobjects = resources
        .as_ref()
        .and_then(|r| r.get::<Dict<'_>>(b"XObject"));
    let (patch, had_bg_image) = extract_patch_layers(
        &new_stmts,
        xobjects.as_ref(),
        Some(prefix),
        base_transform,
        f64::from(py0),
        f64::from(py1),
    )?;
    // If an image sat behind the edited line, render the background band ONCE
    // with the edited literal blanked to `()`.
    let bg_band = if had_bg_image {
        let blank_bytes = blank_pdf_literal(new_bytes, hint.str_start, hint.new_bytes.len())?;
        let blank_pdf = Pdf::new(blank_bytes).ok()?;
        let blank_page = blank_pdf.pages().get(prev.current as usize)?;
        let cache = RenderCache::new();
        let interp = InterpreterSettings::default();
        let settings = RenderSettings::default();
        Some(Arc::new(with_worker_scratch(|scratch| {
            render_strip_bgra(
                blank_page,
                &cache,
                &interp,
                &settings,
                scratch,
                base_transform,
                prev.pixel_width as u16,
                py0,
                (py1 - py0) as u16,
            )
        })))
    } else {
        None
    };
    let (mini_bytes, len_pos) = build_mini_pdf(&new_pdf, new_page, &patch)?;
    // Find the unique `(<new_bytes>) Tj\n` placeholder inside the mini-PDF.
    let mut needle = Vec::with_capacity(hint.new_bytes.len() + 6);
    needle.push(b'(');
    needle.extend_from_slice(&hint.new_bytes);
    needle.extend_from_slice(b") Tj\n");
    let first = mini_bytes.windows(needle.len()).position(|w| w == needle)?;
    if mini_bytes[first + 1..]
        .windows(needle.len())
        .any(|w| w == needle)
    {
        return None;
    }
    let lit_start = first + 1;
    let lit_end = lit_start + hint.new_bytes.len();
    let base_stream_len = patch.stream.len() - hint.new_bytes.len();
    let fast_text = build_cached_fast_text(
        &new_pdf,
        new_page,
        &mini_bytes,
        &patch,
        bg_band.is_some(),
        base_transform,
        prev.pixel_width,
        prev.pixel_height,
        py0,
        py1,
    )
    .map(Arc::new);
    Some(Arc::new(MiniTemplate {
        content_obj_id: hint.content_obj_id,
        old_str_start: hint.str_start,
        old_str_len: hint.new_bytes.len(),
        template_str_len: hint.new_bytes.len(),
        base_transform,
        py0,
        py1,
        prefix: mini_bytes[..lit_start].into(),
        suffix: mini_bytes[lit_end..].into(),
        len_pos,
        base_stream_len,
        mini_obj_id: 4,
        bg_band,
        fast_text,
    }))
}

// Keep the stream length and all file offsets intact by padding after ().
fn blank_pdf_literal(pdf: &[u8], start: usize, len: usize) -> Option<Arc<Vec<u8>>> {
    let end = start.checked_add(len)?;
    if pdf.get(start.checked_sub(1)?) != Some(&b'(') || pdf.get(end) != Some(&b')') {
        return None;
    }
    let mut out = pdf.to_vec();
    out[start..=end].fill(b' ');
    out[start] = b')';
    Some(Arc::new(out))
}

/// Render a full single page via `hayro` (used for cold live renders or
/// non-incremental fallback when exact pixels are requested).
#[cfg(test)]
pub(super) fn render_full_page_for_test(
    bytes: Arc<Vec<u8>>,
    request: PageRequest,
) -> Option<RasterizedPage> {
    let pdf = Pdf::new(bytes).ok()?;
    let pages = pdf.pages();
    let count = u32::try_from(pages.len()).ok()?;
    let current = request.index.min(count - 1);
    let page = &pages[current as usize];
    let (pw, ph) = page.render_dimensions();
    let layout =
        refract_native::pdf_raster::page_layout(f64::from(pw), f64::from(ph), request).ok()?;
    let base_transform = Affine::scale(f64::from(layout.pixel_width) / f64::from(pw))
        * page.initial_transform(true).to_kurbo();
    let cache = RenderCache::new();
    let interp = InterpreterSettings::default();
    let settings = RenderSettings::default();
    let bgra = with_worker_scratch(|scratch| {
        render_strip_bgra(
            page,
            &cache,
            &interp,
            &settings,
            scratch,
            base_transform,
            layout.pixel_width as u16,
            0,
            layout.pixel_height as u16,
        )
    });
    let buffer = RgbaImage::from_raw(layout.pixel_width, layout.pixel_height, bgra)?;
    Some(RasterizedPage {
        current,
        count,
        width: layout.width,
        height: layout.height,
        image: asset_image::frame_image_bgra(buffer),
    })
}

fn compute_strip_ranges(pixel_height: u32) -> Vec<(u32, u32)> {
    let mut ranges = Vec::with_capacity((pixel_height as usize).div_ceil(STRIP_HEIGHT_PX as usize));
    let mut y = 0u32;
    while y < pixel_height {
        let h = STRIP_HEIGHT_PX.min(pixel_height - y);
        ranges.push((y, h));
        y += h;
    }
    ranges
}

#[allow(clippy::too_many_arguments)]
fn render_strip_bgra<'a>(
    page: &'a Page<'a>,
    cache: &RenderCache<'a>,
    interp: &InterpreterSettings,
    settings: &RenderSettings,
    scratch: &mut WorkerScratch,
    base_transform: Affine,
    width: u16,
    y_px: u32,
    height: u16,
) -> Vec<u8> {
    render_strip_into_scratch(
        page,
        cache,
        interp,
        settings,
        scratch,
        base_transform,
        width,
        y_px,
        height,
        true,
    );
    let mut bytes = scratch.pixmap.data_as_u8_slice().to_vec();
    rgba_to_bgra_inplace(&mut bytes);
    bytes
}

#[allow(clippy::too_many_arguments)]
fn render_strip_into_scratch<'a>(
    page: &'a Page<'a>,
    cache: &RenderCache<'a>,
    interp: &InterpreterSettings,
    settings: &RenderSettings,
    scratch: &mut WorkerScratch,
    base_transform: Affine,
    width: u16,
    y_px: u32,
    height: u16,
    opaque_white: bool,
) {
    let transform = Affine::translate((0.0, -f64::from(y_px))) * base_transform;
    scratch.context.reset_and_resize(width, height);
    render_into(
        page,
        cache,
        interp,
        settings,
        &mut scratch.context,
        transform,
    );
    scratch.context.flush();
    scratch.pixmap.resize(width, height);
    scratch.context.render_with(
        &mut scratch.pixmap,
        &mut scratch.resources,
        RasterizerSettings {
            target_init: TargetInit::Clear(if opaque_white { WHITE } else { TRANSPARENT }),
            ..Default::default()
        },
    );
}

#[inline]
fn blend_premul_bgra_over_opaque(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<4>().0)
    {
        let sa = s[3];
        if sa == 0 {
            continue;
        }
        if sa == 255 {
            *d = *s;
            continue;
        }
        let inv = 255 - sa as u16;
        d[0] = s[0].saturating_add(((d[0] as u16 * inv + 127) / 255) as u8);
        d[1] = s[1].saturating_add(((d[1] as u16 * inv + 127) / 255) as u8);
        d[2] = s[2].saturating_add(((d[2] as u16 * inv + 127) / 255) as u8);
        d[3] = 255;
    }
}

fn render_fast_sprites_into_scratch(
    fast: &CachedFastText,
    new_bytes: &[u8],
    bg_band: Option<&[u8]>,
    out_bgra: &mut Vec<u8>,
    width: u32,
    py0: u32,
    patch_h: u32,
) -> bool {
    let mut resolved: [Option<&CachedAsciiSprite>; 256] = [None; 256];
    let mut len = 0usize;
    for &b in new_bytes {
        let Some(idx) = b.checked_sub(0x20).map(usize::from) else {
            return false;
        };
        let Some(Some(glyph)) = fast.glyphs.get(idx) else {
            return false;
        };
        if len >= resolved.len() {
            return false;
        }
        resolved[len] = Some(glyph);
        len += 1;
    }
    let expected_len = width as usize * patch_h as usize * 4;
    if let Some(bg) = bg_band {
        if bg.len() != expected_len {
            return false;
        }
        out_bgra.clear();
        out_bgra.extend_from_slice(bg);
    } else if let Some(static_bg) = fast.static_before_bgra.as_deref() {
        if static_bg.len() != expected_len {
            return false;
        }
        out_bgra.clear();
        out_bgra.extend_from_slice(static_bg);
    } else {
        out_bgra.clear();
        out_bgra.resize(expected_len, 255);
    }

    let [cr, cg, cb] = fast.color_rgb;
    let w_i = width as i32;
    let h_i = patch_h as i32;
    let row_bytes = width as usize * 4;
    let shift_edited = Affine::translate((0.0, -f64::from(py0))) * fast.edited_transform;
    let mut x = 0.0f64;
    for glyph in resolved[..len].iter().flatten() {
        let tf = shift_edited * Affine::translate((x, 0.0)) * glyph.local_transform;
        let [_, _, _, _, e, f] = tf.as_coeffs();
        let steps = (e * 4.0).round() as i64;
        let ix = steps.div_euclid(4) as i32;
        let subpixel = steps.rem_euclid(4) as usize;
        let iy = f.round() as i32;
        if let Some(sprite) = glyph.subpixels[subpixel].as_ref() {
            let base_x = ix + sprite.ox;
            let base_y = iy + sprite.oy;
            let x0 = base_x.max(0);
            let y0 = base_y.max(0);
            let x1 = (base_x + i32::from(sprite.w)).min(w_i);
            let y1 = (base_y + i32::from(sprite.h)).min(h_i);
            let sw = usize::from(sprite.w);
            for dy in y0..y1 {
                let sy = (dy - base_y) as usize;
                let dst_row_off = dy as usize * row_bytes;
                let src_row_off = sy * sw;
                for dx in x0..x1 {
                    let cov = sprite.alpha[src_row_off + (dx - base_x) as usize];
                    if cov == 0 {
                        continue;
                    }
                    let di = dst_row_off + dx as usize * 4;
                    if cov == 255 {
                        out_bgra[di] = cb;
                        out_bgra[di + 1] = cg;
                        out_bgra[di + 2] = cr;
                        out_bgra[di + 3] = 255;
                    } else {
                        let a = u16::from(cov);
                        let inv = 255 - a;
                        out_bgra[di] =
                            ((u16::from(cb) * a + u16::from(out_bgra[di]) * inv + 127) / 255) as u8;
                        out_bgra[di + 1] =
                            ((u16::from(cg) * a + u16::from(out_bgra[di + 1]) * inv + 127) / 255)
                                as u8;
                        out_bgra[di + 2] =
                            ((u16::from(cr) * a + u16::from(out_bgra[di + 2]) * inv + 127) / 255)
                                as u8;
                        out_bgra[di + 3] = 255;
                    }
                }
            }
        }
        x += glyph.advance_x;
    }

    if let Some(after) = fast.static_after_bgra.as_deref() {
        if after.len() != expected_len {
            return false;
        }
        blend_premul_bgra_over_opaque(out_bgra, after);
    }
    true
}

struct CollectedGlyph {
    char_code: u32,
    local_transform: Affine,
    color_rgba: [u8; 4],
    bbox: Rect,
    hinted: bool,
}

struct OutlineCollector<'h> {
    hinting: bool,
    hinting_cache: &'h HintingCache,
    hint_transform: Affine,
    glyphs: Vec<CollectedGlyph>,
    unsupported: bool,
}

impl OutlineCollector<'_> {
    fn reset(&mut self) {
        self.glyphs.clear();
        self.unsupported = false;
    }
}

impl HayroDevice<'_> for OutlineCollector<'_> {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'_>, _: &DrawMode) {
        self.unsupported = true;
    }

    fn push_clip_path(&mut self, _: &HayroClipPath) {
        self.unsupported = true;
    }

    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'_>>,
        _: HayroBlendMode,
        _: bool,
        _: bool,
    ) {
        self.unsupported = true;
    }

    fn draw_glyph_run(
        &mut self,
        glyph_run: &GlyphRun<'_, '_>,
        props: DrawProps<'_>,
        draw_mode: &DrawMode,
    ) {
        if self.unsupported {
            return;
        }
        if props.soft_mask.is_some()
            || !matches!(props.blend_mode, HayroBlendMode::Normal)
            || !matches!(draw_mode, DrawMode::Fill(_))
            || glyph_run.writing_mode() != WritingMode::Horizontal
        {
            self.unsupported = true;
            return;
        }
        let HayroPaint::Color(color) = &props.paint else {
            self.unsupported = true;
            return;
        };
        let color_rgba = color.to_rgba().to_rgba8();
        for glyph in glyph_run.glyphs() {
            let Glyph::Outline(outline) = &**glyph else {
                self.unsupported = true;
                return;
            };
            let local_transform = glyph.transform();
            let world_transform = self.hint_transform * props.transform * local_transform;
            let [a, b, cc, d, e, f] = world_transform.as_coeffs();
            let ppem = d.abs() * 1000.0;
            let (path, final_world, hinted) =
                if self.hinting && b == 0.0 && (4.0..=128.0).contains(&ppem) {
                    if let Some(h) = outline.hinted_outline(ppem as f32, self.hinting_cache) {
                        (h, Affine::new([a, b, cc, d, e, f.round()]), true)
                    } else {
                        (outline.outline(), world_transform, false)
                    }
                } else {
                    (outline.outline(), world_transform, false)
                };
            let bbox = if path.elements().is_empty() {
                Rect::ZERO
            } else {
                (final_world * path).bounding_box()
            };
            self.glyphs.push(CollectedGlyph {
                char_code: outline.char_code(),
                local_transform,
                color_rgba,
                bbox,
                hinted,
            });
        }
    }

    fn draw_image(&mut self, _: HayroImage<'_, '_>, _: ImageDrawProps<'_>) {
        self.unsupported = true;
    }

    fn pop_clip(&mut self) {
        self.unsupported = true;
    }

    fn pop_transparency_group(&mut self) {
        self.unsupported = true;
    }
}

#[allow(clippy::too_many_arguments)]
fn render_mini_layer_bgra(
    source_pdf: &Pdf,
    source_page: &Page<'_>,
    fonts: &[Vec<u8>],
    stream: &[u8],
    base_transform: Affine,
    width: u32,
    y_px: u32,
    height: u32,
    opaque_white: bool,
) -> Option<Vec<u8>> {
    let layer_patch = MiniPatch {
        stream: stream.to_vec(),
        fonts: fonts.to_vec(),
        edited_block: None,
        edited_setup: None,
        edited_trm: None,
    };
    let (bytes, _) = build_mini_pdf(source_pdf, source_page, &layer_patch)?;
    let pdf = Pdf::new(bytes).ok()?;
    let page = pdf.pages().first()?;
    let cache = RenderCache::new();
    let interp = InterpreterSettings::default();
    let settings = RenderSettings::default();
    Some(with_worker_scratch(|scratch| {
        render_strip_into_scratch(
            page,
            &cache,
            &interp,
            &settings,
            scratch,
            base_transform,
            width as u16,
            y_px,
            height as u16,
            opaque_white,
        );
        let mut out = scratch.pixmap.data_as_u8_slice().to_vec();
        rgba_to_bgra_inplace(&mut out);
        out
    }))
}

#[allow(clippy::too_many_arguments)]
fn build_cached_fast_text(
    source_pdf: &Pdf,
    source_page: &Page<'_>,
    mini_bytes: &Arc<Vec<u8>>,
    patch: &MiniPatch,
    has_bg_band: bool,
    base_transform: Affine,
    pixel_width: u32,
    pixel_height: u32,
    py0: u32,
    py1: u32,
) -> Option<CachedFastText> {
    let edited_block = patch.edited_block.as_ref()?;
    let edited_setup = patch.edited_setup.as_ref()?;
    let edited_trm = Affine::new(patch.edited_trm?);
    let patch_h = py1.checked_sub(py0)?;
    if patch_h == 0 || patch_h > 256 || pixel_width == 0 || pixel_height == 0 {
        return None;
    }
    let pdf = Pdf::new(mini_bytes.clone()).ok()?;
    let page = pdf.pages().first()?;
    let resources = page.resources();
    let interp_cache = InterpreterCache::new();
    let interp_settings = InterpreterSettings::default();
    let hinting = RenderSettings::default().hinting;
    let hinting_cache = HintingCache::new();

    // Ensure the patch band lies strictly inside the page crop box so we never
    // need per-sprite crop clipping during blits.
    let target = Rect::new(0.0, 0.0, f64::from(pixel_width), f64::from(patch_h));
    let shifted_base = Affine::translate((0.0, -f64::from(py0))) * base_transform;
    let crop_box = page.intersected_crop_box().to_kurbo();
    let [ba, bb, bc, bd, _, _] = shifted_base.as_coeffs();
    let axis_aligned = (bb == 0.0 && bc == 0.0) || (ba == 0.0 && bd == 0.0);
    let mapped_crop_box = shifted_base
        .transform_rect_bbox(crop_box)
        .inflate(1.0 / 256.0, 1.0 / 256.0);
    if !axis_aligned || !mapped_crop_box.contains_rect(target) {
        return None;
    }

    let setup_bytes = &patch.stream[edited_setup.clone()];
    let edited_transform = base_transform * edited_trm;
    let shifted_edited = Affine::translate((0.0, -f64::from(py0))) * edited_transform;
    let [_, _, _, _, e0, f0] = shifted_edited.as_coeffs();
    let base_inv = base_transform.inverse();
    if !base_inv.as_coeffs().iter().all(|v| v.is_finite()) {
        return None;
    }

    let mut ctx = HayroContext::new(
        Affine::IDENTITY,
        target,
        &interp_cache,
        page.xref(),
        interp_settings.clone(),
    );
    let mut collector = OutlineCollector {
        hinting,
        hinting_cache: &hinting_cache,
        hint_transform: shifted_edited,
        glyphs: Vec::new(),
        unsupported: false,
    };

    // Pick a single-byte probe glyph that renders to one opaque outline glyph.
    let mut probe_stream = Vec::with_capacity(setup_bytes.len() + 64);
    let mut probe_char = None;
    let mut color_rgba = None;
    for candidate in *b"IAa0x.-" {
        probe_stream.clear();
        probe_stream.extend_from_slice(setup_bytes);
        probe_stream.extend_from_slice(b"1 0 0 1 0 0 Tm\n(");
        probe_stream.push(candidate);
        probe_stream.extend_from_slice(b") Tj\nET\nQ\n");
        collector.reset();
        interpret(
            TypedIter::new(&probe_stream),
            resources,
            &mut ctx,
            &mut collector,
        );
        if collector.unsupported {
            return None;
        }
        if collector.glyphs.len() == 1
            && collector.glyphs[0].char_code == u32::from(candidate)
            && collector.glyphs[0].color_rgba[3] == 255
        {
            probe_char = Some(candidate);
            color_rgba = Some(collector.glyphs[0].color_rgba);
            break;
        }
    }
    let probe = probe_char?;
    let color_rgba = color_rgba?;
    let color_rgb = [color_rgba[0], color_rgba[1], color_rgba[2]];

    struct MeasuredGlyph {
        byte: u8,
        advance_x: f64,
        local_transform: Affine,
        y_offset: f64,
        has_ink: bool,
    }
    let mut measured: Vec<MeasuredGlyph> = Vec::with_capacity(92);
    let mut rel_x0 = f64::INFINITY;
    let mut rel_y0 = f64::INFINITY;
    let mut rel_x1 = f64::NEG_INFINITY;
    let mut rel_y1 = f64::NEG_INFINITY;
    for byte in 0x20u8..=0x7E {
        if matches!(byte, b'(' | b')' | b'\\') {
            continue;
        }
        probe_stream.clear();
        probe_stream.extend_from_slice(setup_bytes);
        probe_stream.extend_from_slice(b"1 0 0 1 0 0 Tm\n(");
        probe_stream.push(byte);
        probe_stream.push(probe);
        probe_stream.extend_from_slice(b") Tj\nET\nQ\n");
        collector.reset();
        interpret(
            TypedIter::new(&probe_stream),
            resources,
            &mut ctx,
            &mut collector,
        );
        if collector.unsupported {
            return None;
        }
        match collector.glyphs.as_slice() {
            [g0, g1]
                if g0.char_code == u32::from(byte)
                    && g1.char_code == u32::from(probe)
                    && g0.color_rgba == color_rgba =>
            {
                let advance_x = g1.local_transform.as_coeffs()[4];
                if !advance_x.is_finite() {
                    return None;
                }
                let local_f = (shifted_edited * g0.local_transform).as_coeffs()[5];
                if !g0.hinted && (local_f - local_f.round()).abs() > 1e-6 {
                    return None;
                }
                let has_ink = !g0.bbox.is_zero_area();
                if has_ink {
                    if g0.bbox.width() > 128.0 || g0.bbox.height() > 128.0 {
                        return None;
                    }
                    let ax = e0.floor();
                    let ay = local_f.round();
                    rel_x0 = rel_x0.min(g0.bbox.x0 - ax);
                    rel_y0 = rel_y0.min(g0.bbox.y0 - ay);
                    rel_x1 = rel_x1.max(g0.bbox.x1 - ax);
                    rel_y1 = rel_y1.max(g0.bbox.y1 - ay);
                }
                measured.push(MeasuredGlyph {
                    byte,
                    advance_x,
                    local_transform: g0.local_transform,
                    y_offset: local_f - f0,
                    has_ink,
                });
            }
            [g1] if g1.char_code == u32::from(probe) => {
                let advance_x = g1.local_transform.as_coeffs()[4];
                if !advance_x.is_finite() {
                    return None;
                }
                measured.push(MeasuredGlyph {
                    byte,
                    advance_x,
                    local_transform: Affine::IDENTITY,
                    y_offset: 0.0,
                    has_ink: false,
                });
            }
            _ => continue,
        }
    }

    let mut glyphs: Box<[Option<CachedAsciiSprite>; 95]> = Box::new(std::array::from_fn(|_| None));
    for m in &measured {
        glyphs[usize::from(m.byte - 0x20)] = Some(CachedAsciiSprite {
            advance_x: m.advance_x,
            local_transform: m.local_transform,
            subpixels: [None, None, None, None],
        });
    }

    // Pre-rasterize all inked (byte, subpixel) pairs using `hayro` itself so
    // glyph sprites match `glyph_caching: true` / `ab_glyph_rasterizer` exactly.
    if rel_x0.is_finite() {
        let pad_left = (-rel_x0.floor()).max(0.0) as i32 + 2;
        let pad_top = (-rel_y0.floor()).max(0.0) as i32 + 2;
        let cell_w = ((rel_x1.ceil() - rel_x0.floor()) as i32 + 6).max(8) as u32;
        let cell_h = ((rel_y1.ceil() - rel_y0.floor()) as i32 + 6).max(8) as u32;
        let cols = pixel_width / cell_w;
        let max_rows = pixel_height / cell_h;
        if cols == 0 || max_rows == 0 {
            return None;
        }
        let max_cells = (cols * max_rows) as usize;
        let mut jobs: Vec<(u8, usize, f64)> = Vec::with_capacity(measured.len() * 4);
        for m in &measured {
            if m.has_ink {
                for sp in 0..4usize {
                    jobs.push((m.byte, sp, m.y_offset));
                }
            }
        }
        for batch in jobs.chunks(max_cells) {
            let rows_used = (batch.len() as u32).div_ceil(cols);
            let atlas_h = rows_used * cell_h;
            let mut atlas_stream = Vec::with_capacity(batch.len() * (setup_bytes.len() + 64));
            let mut slots: Vec<(u8, usize, i32, i32, i32, i32)> = Vec::with_capacity(batch.len());
            for (i, &(byte, sp, y_offset)) in batch.iter().enumerate() {
                let col = i as u32 % cols;
                let row = i as u32 / cols;
                let origin_x = (col * cell_w) as i32 + pad_left;
                let origin_y = (row * cell_h) as i32 + pad_top;
                let target_e = f64::from(origin_x) + sp as f64 / 4.0;
                let target_f = f64::from(origin_y);
                let cm = base_inv
                    * Affine::translate((target_e - e0, target_f - (f0 + y_offset)))
                    * shifted_edited;
                let mc = cm.as_coeffs();
                atlas_stream.extend_from_slice(
                    format!(
                        "q\n{:.9} {:.9} {:.9} {:.9} {:.9} {:.9} cm\n",
                        mc[0], mc[1], mc[2], mc[3], mc[4], mc[5]
                    )
                    .as_bytes(),
                );
                atlas_stream.extend_from_slice(&setup_bytes[2..]); // skip duplicate `q\n`
                atlas_stream.extend_from_slice(b"1 0 0 1 0 0 Tm\n(");
                atlas_stream.push(byte);
                atlas_stream.extend_from_slice(b") Tj\nET\nQ\nQ\n");
                slots.push((
                    byte,
                    sp,
                    origin_x,
                    origin_y,
                    (col * cell_w) as i32,
                    (row * cell_h) as i32,
                ));
            }
            let atlas_patch = MiniPatch {
                stream: atlas_stream,
                fonts: patch.fonts.clone(),
                edited_block: None,
                edited_setup: None,
                edited_trm: None,
            };
            let (atlas_bytes, _) = build_mini_pdf(source_pdf, source_page, &atlas_patch)?;
            let atlas_pdf = Pdf::new(atlas_bytes).ok()?;
            let atlas_page = atlas_pdf.pages().first()?;
            let atlas_cache = RenderCache::new();
            let atlas_settings = RenderSettings::default();
            let atlas_rgba = with_worker_scratch(|scratch| {
                render_strip_into_scratch(
                    atlas_page,
                    &atlas_cache,
                    &interp_settings,
                    &atlas_settings,
                    scratch,
                    base_transform,
                    pixel_width as u16,
                    0,
                    atlas_h as u16,
                    false,
                );
                scratch.pixmap.data_as_u8_slice().to_vec()
            });
            let stride = pixel_width as usize * 4;
            for (byte, sp, origin_x, origin_y, cx, cy) in slots {
                let mut min_x = cell_w as i32;
                let mut min_y = cell_h as i32;
                let mut max_x = -1i32;
                let mut max_y = -1i32;
                for y in 0..cell_h as i32 {
                    let row_off = (cy + y) as usize * stride;
                    for x in 0..cell_w as i32 {
                        let a = atlas_rgba[row_off + (cx + x) as usize * 4 + 3];
                        if a != 0 {
                            min_x = min_x.min(x);
                            min_y = min_y.min(y);
                            max_x = max_x.max(x);
                            max_y = max_y.max(y);
                        }
                    }
                }
                if max_x >= min_x {
                    let w = (max_x - min_x + 1) as u16;
                    let h = (max_y - min_y + 1) as u16;
                    let mut alpha = Vec::with_capacity(usize::from(w) * usize::from(h));
                    for y in min_y..=max_y {
                        let row_off = (cy + y) as usize * stride;
                        for x in min_x..=max_x {
                            alpha.push(atlas_rgba[row_off + (cx + x) as usize * 4 + 3]);
                        }
                    }
                    if let Some(entry) = glyphs[usize::from(byte - 0x20)].as_mut() {
                        entry.subpixels[sp] = Some(GlyphSprite {
                            ox: (cx + min_x) - origin_x,
                            oy: (cy + min_y) - origin_y,
                            w,
                            h,
                            alpha,
                        });
                    }
                }
            }
        }
    }

    let static_before_bgra = if !has_bg_band && edited_block.start > 0 {
        Some(render_mini_layer_bgra(
            source_pdf,
            source_page,
            &patch.fonts,
            &patch.stream[..edited_block.start],
            base_transform,
            pixel_width,
            py0,
            patch_h,
            true,
        )?)
    } else {
        None
    };
    let static_after_bgra = if edited_block.end < patch.stream.len() {
        Some(render_mini_layer_bgra(
            source_pdf,
            source_page,
            &patch.fonts,
            &patch.stream[edited_block.end..],
            base_transform,
            pixel_width,
            py0,
            patch_h,
            false,
        )?)
    } else {
        None
    };

    Some(CachedFastText {
        static_before_bgra,
        static_after_bgra,
        color_rgb,
        edited_transform,
        glyphs,
    })
}

#[allow(clippy::too_many_arguments)]
fn render_strips_parallel(
    pdf_bytes: &Arc<Vec<u8>>,
    page_index: usize,
    dirty_indices: &[usize],
    strip_ranges: &[(u32, u32)],
    pixel_width: u32,
    _pixel_height: u32,
    pw: f32,
    _ph: f32,
) -> Option<Vec<(usize, Arc<RenderImage>)>> {
    let workers = dirty_indices.len().min(
        std::thread::available_parallelism()
            .map_or(2, |n| n.get())
            .clamp(2, 4),
    );
    let chunk_size = dirty_indices.len().div_ceil(workers);
    let chunks: Vec<&[usize]> = dirty_indices.chunks(chunk_size).collect();
    let scale = f64::from(pixel_width) / f64::from(pw);
    let interp = InterpreterSettings::default();
    let settings = RenderSettings::default();
    let mut parts: Vec<Vec<(usize, Arc<RenderImage>)>> = std::thread::scope(|scope| {
        let handles: Vec<_> = chunks
            .into_iter()
            .map(|chunk| {
                let bytes = pdf_bytes.clone();
                let interp = &interp;
                let settings = &settings;
                scope.spawn(move || -> Option<Vec<(usize, Arc<RenderImage>)>> {
                    let pdf = Pdf::new(bytes).ok()?;
                    let page = pdf.pages().get(page_index)?;
                    let cache = RenderCache::new();
                    let base_transform =
                        Affine::scale(scale) * page.initial_transform(true).to_kurbo();
                    with_worker_scratch(|scratch| {
                        let mut out = Vec::with_capacity(chunk.len());
                        for &idx in chunk {
                            let (y_px, h_px) = strip_ranges[idx];
                            let bgra = render_strip_bgra(
                                page,
                                &cache,
                                interp,
                                settings,
                                scratch,
                                base_transform,
                                pixel_width as u16,
                                y_px,
                                h_px as u16,
                            );
                            out.push((idx, frame_padded_strip(&bgra, pixel_width, h_px)?));
                        }
                        Some(out)
                    })
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().ok().flatten())
            .collect::<Option<Vec<_>>>()
    })?;
    let mut merged = Vec::with_capacity(dirty_indices.len());
    for mut part in parts.drain(..) {
        merged.append(&mut part);
    }
    merged.sort_by_key(|(idx, _)| *idx);
    Some(merged)
}

#[inline]
fn rgba_to_bgra_inplace(bytes: &mut [u8]) {
    for px in bytes.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
}

fn fill_strip_side_pads(row: &mut [u8], inner_bytes: usize) {
    let pad_bytes = STRIP_PAD_PX as usize * 4;
    let first = [
        row[pad_bytes],
        row[pad_bytes + 1],
        row[pad_bytes + 2],
        row[pad_bytes + 3],
    ];
    row[..pad_bytes].copy_from_slice(&first);
    let last_start = pad_bytes + inner_bytes - 4;
    let last = [
        row[last_start],
        row[last_start + 1],
        row[last_start + 2],
        row[last_start + 3],
    ];
    row[pad_bytes + inner_bytes..pad_bytes + inner_bytes + pad_bytes].copy_from_slice(&last);
}

fn pad_strip_bgra(src: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let pad = STRIP_PAD_PX as usize;
    let src_row_bytes = (width as usize).checked_mul(4)?;
    let dst_row_bytes = (width as usize).checked_add(2 * pad)?.checked_mul(4)?;
    let dst_h = (height as usize).checked_add(2 * pad)?;
    if src.len() != src_row_bytes.checked_mul(height as usize)? {
        return None;
    }
    if height == 0 || width == 0 {
        return None;
    }
    let mut out = vec![0u8; dst_row_bytes.checked_mul(dst_h)?];
    let pad_bytes = pad * 4;
    for r in 0..height as usize {
        let src_start = r * src_row_bytes;
        let dst_row_start = (r + pad) * dst_row_bytes;
        let dst_row = &mut out[dst_row_start..dst_row_start + dst_row_bytes];
        dst_row[pad_bytes..pad_bytes + src_row_bytes]
            .copy_from_slice(&src[src_start..src_start + src_row_bytes]);
        fill_strip_side_pads(dst_row, src_row_bytes);
    }
    let (top, rest) = out.split_at_mut(dst_row_bytes);
    top.copy_from_slice(&rest[..dst_row_bytes]);
    let last_inner_start = height as usize * dst_row_bytes;
    let bottom_start = (height as usize + pad) * dst_row_bytes;
    let (head, bottom) = out.split_at_mut(bottom_start);
    bottom.copy_from_slice(&head[last_inner_start..last_inner_start + dst_row_bytes]);
    Some(out)
}

fn frame_padded_strip(bgra: &[u8], width: u32, height: u32) -> Option<Arc<RenderImage>> {
    let padded = pad_strip_bgra(bgra, width, height)?;
    let buffer = RgbaImage::from_raw(width + 2 * STRIP_PAD_PX, height + 2 * STRIP_PAD_PX, padded)?;
    Some(asset_image::frame_image_bgra(buffer))
}

fn strip_inner_eq(padded: &[u8], width: u32, height: u32, unpadded: &[u8]) -> bool {
    let pad = STRIP_PAD_PX as usize;
    let pad_bytes = pad * 4;
    let Some(src_row_bytes) = (width as usize).checked_mul(4) else {
        return false;
    };
    let Some(padded_row_bytes) = (width as usize)
        .checked_add(2 * pad)
        .and_then(|w| w.checked_mul(4))
    else {
        return false;
    };
    if padded.len() != padded_row_bytes * (height as usize + 2 * pad)
        || unpadded.len() != src_row_bytes * height as usize
    {
        return false;
    }
    for r in 0..height as usize {
        let p_start = (r + pad) * padded_row_bytes + pad_bytes;
        let u_start = r * src_row_bytes;
        if padded[p_start..p_start + src_row_bytes] != unpadded[u_start..u_start + src_row_bytes] {
            return false;
        }
    }
    true
}

#[inline]
fn rgba_to_bgra_u32(p: u32) -> u32 {
    (p & 0xFF00_FF00) | ((p & 0x00FF_0000) >> 16) | ((p & 0x0000_00FF) << 16)
}

#[inline]
fn rgba_row_matches_bgra(bgra: &[u8], rgba: &[u8]) -> bool {
    bgra.as_chunks::<4>()
        .0
        .iter()
        .zip(rgba.as_chunks::<4>().0)
        .all(|(b, r)| u32::from_ne_bytes(*b) == rgba_to_bgra_u32(u32::from_ne_bytes(*r)))
}

#[inline]
fn finish_patched_strip_edges(
    updated: &mut [u8],
    padded_row_bytes: usize,
    dst_row: u32,
    copy_rows: u32,
    strip_h: u32,
) {
    if dst_row == 0 {
        let (top, rest) = updated.split_at_mut(padded_row_bytes);
        top.copy_from_slice(&rest[..padded_row_bytes]);
    }
    if dst_row + copy_rows >= strip_h {
        let last_inner_start = strip_h as usize * padded_row_bytes;
        let bottom_start = (strip_h as usize + STRIP_PAD_PX as usize) * padded_row_bytes;
        let (head, bottom) = updated.split_at_mut(bottom_start);
        bottom.copy_from_slice(&head[last_inner_start..last_inner_start + padded_row_bytes]);
    }
}

/// Patch inner rows `[dst_row, dst_row + copy_rows)` of a padded BGRA strip
/// directly from an unpadded RGBA patch buffer, avoiding any intermediate
/// full-strip clone or separate swizzle pass.
#[allow(clippy::too_many_arguments)]
fn patch_padded_strip_from_rgba(
    old_padded: &[u8],
    width: u32,
    strip_h: u32,
    dst_row: u32,
    patch_rgba: &[u8],
    src_row: u32,
    copy_rows: u32,
) -> Option<Vec<u8>> {
    let pad = STRIP_PAD_PX as usize;
    let pad_bytes = pad * 4;
    let inner_row_bytes = width as usize * 4;
    let padded_row_bytes = (width as usize + 2 * pad) * 4;
    let expected_old = padded_row_bytes * (strip_h as usize + 2 * pad);
    if old_padded.len() != expected_old || copy_rows == 0 {
        return None;
    }
    let mut first_diff = None;
    for r in 0..copy_rows as usize {
        let p_start = (dst_row as usize + r + pad) * padded_row_bytes + pad_bytes;
        let s_start = (src_row as usize + r) * inner_row_bytes;
        if !rgba_row_matches_bgra(
            &old_padded[p_start..p_start + inner_row_bytes],
            &patch_rgba[s_start..s_start + inner_row_bytes],
        ) {
            first_diff = Some(r);
            break;
        }
    }
    let first_diff = first_diff?;
    let mut updated = old_padded.to_vec();
    for r in first_diff..copy_rows as usize {
        let dst_row_start = (dst_row as usize + r + pad) * padded_row_bytes;
        let s_start = (src_row as usize + r) * inner_row_bytes;
        let dst_slice = &mut updated[dst_row_start..dst_row_start + padded_row_bytes];
        let src_slice = &patch_rgba[s_start..s_start + inner_row_bytes];
        for (d, s) in dst_slice[pad_bytes..pad_bytes + inner_row_bytes]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(src_slice.as_chunks::<4>().0)
        {
            *d = [s[2], s[1], s[0], s[3]];
        }
        fill_strip_side_pads(dst_slice, inner_row_bytes);
    }
    finish_patched_strip_edges(&mut updated, padded_row_bytes, dst_row, copy_rows, strip_h);
    Some(updated)
}

/// Composite premultiplied RGBA foreground rows over an opaque BGRA background
/// band directly into a copy of the padded strip, skipping allocation when all
/// overlapping pixels match.
#[allow(clippy::too_many_arguments)]
fn patch_padded_strip_rgba_over_bg(
    old_padded: &[u8],
    width: u32,
    strip_h: u32,
    dst_row: u32,
    fg_rgba: &[u8],
    bg_bgra: &[u8],
    src_row: u32,
    copy_rows: u32,
) -> Option<Vec<u8>> {
    let pad = STRIP_PAD_PX as usize;
    let pad_bytes = pad * 4;
    let inner_row_bytes = width as usize * 4;
    let padded_row_bytes = (width as usize + 2 * pad) * 4;
    let expected_old = padded_row_bytes * (strip_h as usize + 2 * pad);
    if old_padded.len() != expected_old || copy_rows == 0 {
        return None;
    }
    #[inline]
    fn blend_px(bg: [u8; 4], fg: [u8; 4]) -> [u8; 4] {
        let sa = fg[3];
        if sa == 0 {
            return bg;
        }
        if sa == 255 {
            return [fg[2], fg[1], fg[0], 255];
        }
        let inv = 255 - sa as u16;
        [
            fg[2].saturating_add(((bg[0] as u16 * inv + 127) / 255) as u8),
            fg[1].saturating_add(((bg[1] as u16 * inv + 127) / 255) as u8),
            fg[0].saturating_add(((bg[2] as u16 * inv + 127) / 255) as u8),
            255,
        ]
    }
    let mut first_diff = None;
    'search: for r in 0..copy_rows as usize {
        let p_start = (dst_row as usize + r + pad) * padded_row_bytes + pad_bytes;
        let s_start = (src_row as usize + r) * inner_row_bytes;
        let old_row = old_padded[p_start..p_start + inner_row_bytes]
            .as_chunks::<4>()
            .0;
        let fg_row = fg_rgba[s_start..s_start + inner_row_bytes]
            .as_chunks::<4>()
            .0;
        let bg_row = bg_bgra[s_start..s_start + inner_row_bytes]
            .as_chunks::<4>()
            .0;
        for ((&o, &f), &b) in old_row.iter().zip(fg_row).zip(bg_row) {
            if o != blend_px(b, f) {
                first_diff = Some(r);
                break 'search;
            }
        }
    }
    let first_diff = first_diff?;
    let mut updated = old_padded.to_vec();
    for r in first_diff..copy_rows as usize {
        let dst_row_start = (dst_row as usize + r + pad) * padded_row_bytes;
        let s_start = (src_row as usize + r) * inner_row_bytes;
        let dst_slice = &mut updated[dst_row_start..dst_row_start + padded_row_bytes];
        let fg_row = fg_rgba[s_start..s_start + inner_row_bytes]
            .as_chunks::<4>()
            .0;
        let bg_row = bg_bgra[s_start..s_start + inner_row_bytes]
            .as_chunks::<4>()
            .0;
        for ((d, &f), &b) in dst_slice[pad_bytes..pad_bytes + inner_row_bytes]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(fg_row)
            .zip(bg_row)
        {
            *d = blend_px(b, f);
        }
        fill_strip_side_pads(dst_slice, inner_row_bytes);
    }
    finish_patched_strip_edges(&mut updated, padded_row_bytes, dst_row, copy_rows, strip_h);
    Some(updated)
}

/// Patch inner rows `[dst_row, dst_row + copy_rows)` of a padded strip from
/// `patch_bgra` rows `[src_row, src_row + copy_rows)`. Returns `None` if all
/// overlapping inner pixels are already identical.
fn patch_padded_strip(
    old_padded: &[u8],
    width: u32,
    strip_h: u32,
    dst_row: u32,
    patch_bgra: &[u8],
    src_row: u32,
    copy_rows: u32,
) -> Option<Vec<u8>> {
    let pad = STRIP_PAD_PX as usize;
    let pad_bytes = pad * 4;
    let inner_row_bytes = width as usize * 4;
    let padded_row_bytes = (width as usize + 2 * pad) * 4;
    let expected_old = padded_row_bytes * (strip_h as usize + 2 * pad);
    if old_padded.len() != expected_old || copy_rows == 0 {
        return None;
    }
    let mut changed = false;
    for r in 0..copy_rows as usize {
        let p_start = (dst_row as usize + r + pad) * padded_row_bytes + pad_bytes;
        let s_start = (src_row as usize + r) * inner_row_bytes;
        if old_padded[p_start..p_start + inner_row_bytes]
            != patch_bgra[s_start..s_start + inner_row_bytes]
        {
            changed = true;
            break;
        }
    }
    if !changed {
        return None;
    }
    let mut updated = old_padded.to_vec();
    for r in 0..copy_rows as usize {
        let dst_row_start = (dst_row as usize + r + pad) * padded_row_bytes;
        let s_start = (src_row as usize + r) * inner_row_bytes;
        let dst_slice = &mut updated[dst_row_start..dst_row_start + padded_row_bytes];
        dst_slice[pad_bytes..pad_bytes + inner_row_bytes]
            .copy_from_slice(&patch_bgra[s_start..s_start + inner_row_bytes]);
        fill_strip_side_pads(dst_slice, inner_row_bytes);
    }
    finish_patched_strip_edges(&mut updated, padded_row_bytes, dst_row, copy_rows, strip_h);
    Some(updated)
}

/// Compute the visible strip rectangle and the 1-texel-expanded image bounds
/// so `Window::paint_image` crops back to the exact inner texels while keeping
/// the duplicated edge pixels available to linear sampling.
pub(super) fn strip_paint_bounds(
    page_bounds: gpui::Bounds<gpui::Pixels>,
    strip: &PageStrip,
    pixel_width: u32,
    pixel_height: u32,
) -> Option<(gpui::Bounds<gpui::Pixels>, gpui::Bounds<gpui::Pixels>)> {
    if pixel_width == 0 || pixel_height == 0 || strip.height_px == 0 {
        return None;
    }
    let page_h = f32::from(page_bounds.size.height);
    let page_h_px = pixel_height as f32;
    let top = page_bounds.origin.y + gpui::px(strip.y_px as f32 / page_h_px * page_h);
    let bottom =
        page_bounds.origin.y + gpui::px((strip.y_px + strip.height_px) as f32 / page_h_px * page_h);
    let visible = gpui::Bounds::from_corners(
        gpui::point(page_bounds.origin.x, top),
        gpui::point(page_bounds.origin.x + page_bounds.size.width, bottom),
    );
    let pad_x = visible.size.width / pixel_width as f32 * STRIP_PAD_PX as f32;
    let pad_y = visible.size.height / strip.height_px as f32 * STRIP_PAD_PX as f32;
    let image_bounds = gpui::Bounds::new(
        gpui::point(visible.origin.x - pad_x, visible.origin.y - pad_y),
        gpui::size(
            visible.size.width + pad_x * 2.,
            visible.size.height + pad_y * 2.,
        ),
    );
    Some((visible, image_bounds))
}

pub(super) fn paint_strips(
    page_bounds: gpui::Bounds<gpui::Pixels>,
    strips: &[PageStrip],
    pixel_width: u32,
    pixel_height: u32,
    window: &mut gpui::Window,
) {
    for strip in strips {
        if let Some((visible, image_bounds)) =
            strip_paint_bounds(page_bounds, strip, pixel_width, pixel_height)
        {
            let _ = window.paint_image(
                visible,
                image_bounds,
                Default::default(),
                strip.image.clone(),
                0,
                false,
            );
        }
    }
}

/// Returns `true` only when every page attribute outside `/Contents` and every
/// resource referenced by either page is provably identical across revisions.
fn can_diff_pages(old_pdf: &Pdf, old_page: &Page<'_>, new_pdf: &Pdf, new_page: &Page<'_>) -> bool {
    if old_page.render_dimensions() != new_page.render_dimensions() {
        return false;
    }
    if old_page.initial_transform(true) != new_page.initial_transform(true) {
        return false;
    }
    // Reject catalogs with global appearance modifiers (forms, OCG, intents).
    for pdf in [old_pdf, new_pdf] {
        if pdf.xref().has_optional_content_groups() {
            return false;
        }
        let Some(root) = pdf.xref().get::<Dict<'_>>(pdf.xref().root_id()) else {
            return false;
        };
        if !root.keys().all(|k| {
            matches!(
                k.as_ref(),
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
            return false;
        }
    }
    let mut checker = ObjectChecker {
        old: old_pdf,
        new: new_pdf,
        verified: HashSet::new(),
        remaining: MAX_RESOURCE_NODES,
    };
    const CHECKED_KEYS: &[&[u8]] = &[
        b"Resources",
        b"MediaBox",
        b"CropBox",
        b"BleedBox",
        b"TrimBox",
        b"ArtBox",
        b"Rotate",
        b"UserUnit",
        b"Annots",
        b"Group",
        b"Tabs",
    ];
    // Reject if either page introduces an unexpected key outside standard
    // non-visual page/navigation entries.
    let allowed_page_key = |k: &[u8]| {
        CHECKED_KEYS.contains(&k)
            || matches!(
                k,
                b"Type" | b"Parent" | b"Contents" | b"StructParents" | b"ID"
            )
    };
    if !old_page.raw().keys().all(|k| allowed_page_key(k.as_ref()))
        || !new_page.raw().keys().all(|k| allowed_page_key(k.as_ref()))
    {
        return false;
    }
    for &key in CHECKED_KEYS {
        match (
            old_page.raw().get_raw::<Object<'_>>(key),
            new_page.raw().get_raw::<Object<'_>>(key),
        ) {
            (None, None) => {}
            (Some(a), Some(b)) => {
                if !checker.eq_maybe_ref(a, b, 0) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    // Check inherited /Resources and box keys along /Parent chain.
    let mut old_cur = old_page.raw().get_raw::<Object<'_>>(b"Parent");
    let mut new_cur = new_page.raw().get_raw::<Object<'_>>(b"Parent");
    let mut hops = 0usize;
    loop {
        match (old_cur, new_cur) {
            (None, None) => break,
            (Some(MaybeRef::Ref(oa)), Some(MaybeRef::Ref(na))) if oa == na && hops < 16 => {
                hops += 1;
                let Some(od) = old_pdf.xref().get::<Dict<'_>>(oa.into()) else {
                    return false;
                };
                let Some(nd) = new_pdf.xref().get::<Dict<'_>>(na.into()) else {
                    return false;
                };
                for &key in CHECKED_KEYS {
                    match (od.get_raw::<Object<'_>>(key), nd.get_raw::<Object<'_>>(key)) {
                        (None, None) => {}
                        (Some(a), Some(b)) => {
                            if !checker.eq_maybe_ref(a, b, 0) {
                                return false;
                            }
                        }
                        _ => return false,
                    }
                }
                old_cur = od.get_raw::<Object<'_>>(b"Parent");
                new_cur = nd.get_raw::<Object<'_>>(b"Parent");
            }
            _ => return false,
        }
    }
    true
}

struct ObjectChecker<'a> {
    old: &'a Pdf,
    new: &'a Pdf,
    verified: HashSet<ObjRef>,
    remaining: usize,
}

impl ObjectChecker<'_> {
    fn eq_maybe_ref(
        &mut self,
        a: MaybeRef<Object<'_>>,
        b: MaybeRef<Object<'_>>,
        depth: usize,
    ) -> bool {
        if depth > MAX_RESOURCE_DEPTH || self.remaining == 0 {
            return false;
        }
        self.remaining -= 1;
        match (a, b) {
            (MaybeRef::Ref(ra), MaybeRef::Ref(rb)) => {
                if ra != rb {
                    return false;
                }
                if self.verified.contains(&ra) {
                    return true;
                }
                let (Some(oa), Some(ob)) = (
                    self.old.xref().get::<Object<'_>>(ra.into()),
                    self.new.xref().get::<Object<'_>>(rb.into()),
                ) else {
                    return false;
                };
                let same = self.eq_object(&oa, &ob, depth + 1);
                if same {
                    self.verified.insert(ra);
                }
                same
            }
            (MaybeRef::NotRef(oa), MaybeRef::NotRef(ob)) => self.eq_object(&oa, &ob, depth + 1),
            _ => false,
        }
    }

    fn eq_object(&mut self, a: &Object<'_>, b: &Object<'_>, depth: usize) -> bool {
        match (a, b) {
            (Object::Dict(da), Object::Dict(db)) => self.eq_dict(da, db, depth),
            (Object::Stream(sa), Object::Stream(sb)) => self.eq_stream(sa, sb, depth),
            (Object::Array(aa), Object::Array(ab)) => self.eq_array(aa, ab, depth),
            _ => a == b,
        }
    }

    fn eq_dict(&mut self, a: &Dict<'_>, b: &Dict<'_>, depth: usize) -> bool {
        if depth > MAX_RESOURCE_DEPTH || a.data() != b.data() || a.len() != b.len() {
            return false;
        }
        let mut seen = 0usize;
        for (k, va) in a.entries() {
            seen += 1;
            let Some(vb) = b.get_raw::<Object<'_>>(k.as_ref()) else {
                return false;
            };
            if !self.eq_maybe_ref(va, vb, depth) {
                return false;
            }
        }
        seen == a.len()
    }

    fn eq_array(&mut self, a: &Array<'_>, b: &Array<'_>, depth: usize) -> bool {
        if depth > MAX_RESOURCE_DEPTH || a.data() != b.data() {
            return false;
        }
        let mut ia = a.raw_iter();
        let mut ib = b.raw_iter();
        loop {
            match (ia.next(), ib.next()) {
                (Some(va), Some(vb)) => {
                    if !self.eq_maybe_ref(va, vb, depth) {
                        return false;
                    }
                }
                (None, None) => return true,
                _ => return false,
            }
        }
    }

    fn eq_stream(&mut self, a: &Stream<'_>, b: &Stream<'_>, depth: usize) -> bool {
        a.raw_data() == b.raw_data() && self.eq_dict(a.dict(), b.dict(), depth)
    }
}

struct MiniPatch {
    stream: Vec<u8>,
    fonts: Vec<Vec<u8>>,
    edited_block: Option<Range<usize>>,
    edited_setup: Option<Range<usize>>,
    edited_trm: Option<[f64; 6]>,
}

enum DirtyStrips {
    Mask(Vec<bool>, Option<(u32, u32)>, Option<MiniPatch>),
    All,
}

/// Compute which horizontal strips are affected by content-stream edits
/// between `old_page` and `new_page`. Conservative by construction: any
/// unsupported operator, state mismatch after the edited span, or stream
/// exceeding `MAX_CONTENT_STREAM_BYTES` returns `DirtyStrips::All`.
fn compute_dirty_strips(
    new_pdf: &Pdf,
    old_page: &Page<'_>,
    new_page: &Page<'_>,
    base_transform: Affine,
    strip_ranges: &[(u32, u32)],
    pixel_height: u32,
) -> DirtyStrips {
    let (Some(old_bytes), Some(new_bytes)) = (old_page.page_stream(), new_page.page_stream())
    else {
        return DirtyStrips::All;
    };
    if old_bytes.len() > MAX_CONTENT_STREAM_BYTES || new_bytes.len() > MAX_CONTENT_STREAM_BYTES {
        return DirtyStrips::All;
    }
    if old_bytes == new_bytes {
        return DirtyStrips::Mask(vec![false; strip_ranges.len()], None, None);
    }
    let (Some(old_stmts), Some(new_stmts)) = (
        split_content_statements(old_bytes),
        split_content_statements(new_bytes),
    ) else {
        return DirtyStrips::All;
    };
    let mut prefix = 0usize;
    let max_prefix = old_stmts.len().min(new_stmts.len());
    while prefix < max_prefix && old_stmts[prefix].raw == new_stmts[prefix].raw {
        prefix += 1;
    }
    let mut suffix = 0usize;
    let max_suffix = max_prefix - prefix;
    while suffix < max_suffix
        && old_stmts[old_stmts.len() - 1 - suffix].raw
            == new_stmts[new_stmts.len() - 1 - suffix].raw
    {
        suffix += 1;
    }
    let old_mid_end = old_stmts.len() - suffix;
    let new_mid_end = new_stmts.len() - suffix;

    let mut dirty_ranges: Vec<(f64, f64)> = Vec::new();
    let Some((old_end_state, old_stack)) = trace_dirty_range(
        &old_stmts,
        prefix,
        old_mid_end,
        base_transform,
        &mut dirty_ranges,
    ) else {
        return DirtyStrips::All;
    };
    let Some((new_end_state, new_stack)) = trace_dirty_range(
        &new_stmts,
        prefix,
        new_mid_end,
        base_transform,
        &mut dirty_ranges,
    ) else {
        return DirtyStrips::All;
    };
    if old_end_state != new_end_state || old_stack != new_stack {
        // Graphics/text state diverged after the edit (e.g., line wrap shifted
        // downstream text). Fall back to a full parallel re-render.
        return DirtyStrips::All;
    }

    let mut mask = vec![false; strip_ranges.len()];
    let max_y = pixel_height as f64;
    let mut span_min = pixel_height;
    let mut span_max = 0u32;
    for (y0, y1) in dirty_ranges {
        let min_px = y0.min(y1).floor().max(0.0);
        let max_px = y0.max(y1).ceil().min(max_y);
        if max_px > min_px {
            span_min = span_min.min(min_px as u32);
            span_max = span_max.max(max_px as u32);
        }
        for (idx, &(sy, sh)) in strip_ranges.iter().enumerate() {
            let s0 = f64::from(sy);
            let s1 = f64::from(sy + sh);
            if max_px >= s0 && min_px < s1 {
                mask[idx] = true;
            }
        }
    }
    let span = (span_max > span_min).then_some((span_min, span_max));
    let mini = span.and_then(|(py0, py1)| {
        let resources = new_page
            .raw()
            .get::<Dict<'_>>(b"Resources")
            .or_else(|| inherited_dict(new_pdf, new_page.raw(), b"Resources"));
        let xobjects = resources
            .as_ref()
            .and_then(|r| r.get::<Dict<'_>>(b"XObject"));
        extract_mini_patch(
            &new_stmts,
            xobjects.as_ref(),
            base_transform,
            f64::from(py0),
            f64::from(py1),
        )
    });
    DirtyStrips::Mask(mask, span, mini)
}

#[derive(Clone, Copy)]
struct MiniExtras<'a> {
    font_raw: Option<&'a [u8]>,
    color_raw: Option<&'a [u8]>,
    tw_raw: Option<&'a [u8]>,
    tc_raw: Option<&'a [u8]>,
    tz_raw: Option<&'a [u8]>,
    tr_raw: Option<&'a [u8]>,
    tr_strokes: bool,
    ts_raw: Option<&'a [u8]>,
}

/// Build a tiny self-contained content stream containing only the text
/// operations overlapping pixel band `[py0, py1)`. Returns `None` if any
/// Form XObject, overlapping image, path, shading, clipping op, stroked text
/// mode, or unsupported operator is present so the caller falls back cleanly
/// to the full-page render.
fn extract_mini_patch(
    stmts: &[Stmt<'_>],
    xobjects: Option<&Dict<'_>>,
    base_transform: Affine,
    py0: f64,
    py1: f64,
) -> Option<MiniPatch> {
    extract_patch_layers(stmts, xobjects, None, base_transform, py0, py1).map(|(patch, _)| patch)
}

fn extract_patch_layers(
    stmts: &[Stmt<'_>],
    xobjects: Option<&Dict<'_>>,
    edited: Option<usize>,
    base_transform: Affine,
    py0: f64,
    py1: f64,
) -> Option<(MiniPatch, bool)> {
    let mut state = GState::default();
    let mut extras = MiniExtras {
        font_raw: None,
        color_raw: None,
        tw_raw: None,
        tc_raw: None,
        tz_raw: None,
        tr_raw: None,
        tr_strokes: false,
        ts_raw: None,
    };
    let mut stack: Vec<(GState, MiniExtras<'_>)> = Vec::new();
    let mut stream = Vec::with_capacity(128);
    let mut fonts: Vec<Vec<u8>> = Vec::new();
    let mut emitted = 0usize;
    let mut layered = false;
    let mut saw_edit = false;
    let mut edited_block: Option<Range<usize>> = None;
    let mut edited_setup: Option<Range<usize>> = None;
    let mut edited_trm: Option<[f64; 6]> = None;

    let mut advanced = false;
    for (idx, stmt) in stmts.iter().enumerate() {
        // Absolute Tm cannot reproduce a cursor advanced by earlier glyphs.
        match stmt.op {
            b"BT" | b"Tm" | b"Td" | b"TD" | b"T*" => advanced = false,
            b"Tj" | b"TJ" if advanced => return None,
            b"Tj" | b"TJ" | b"'" | b"\"" => advanced = true,
            _ => {}
        }
        match stmt.op {
            b"q" => stack.push((state, extras)),
            b"Q" => {
                if let Some((prev_state, prev_extras)) = stack.pop() {
                    let in_text = state.in_text;
                    state = prev_state;
                    state.in_text = in_text;
                    extras = prev_extras;
                }
            }
            b"cm" => {
                let nums = parse_trailing_nums::<6>(stmt.raw, stmt.op)?;
                state.ctm = mat_mul(nums, state.ctm);
            }
            b"Do" => {
                // Only Image XObjects are bounded by the unit square [0,1]x[0,1].
                // Form XObjects (or missing/ambiguous entries) can draw anywhere.
                let name = parse_do_xobject_name(stmt.raw)?;
                let xobj = xobjects?.get::<Stream<'_>>(&name)?;
                let subtype = xobj
                    .dict()
                    .get::<hayro_syntax::object::Name<'_>>(b"Subtype")?;
                if subtype.as_ref() != b"Image" {
                    return None;
                }
                let ys = [
                    transform_y(state.ctm, base_transform, 0.0, 0.0),
                    transform_y(state.ctm, base_transform, 1.0, 0.0),
                    transform_y(state.ctm, base_transform, 0.0, 1.0),
                    transform_y(state.ctm, base_transform, 1.0, 1.0),
                ];
                let y_min = ys.into_iter().fold(f64::INFINITY, f64::min);
                let y_max = ys.into_iter().fold(f64::NEG_INFINITY, f64::max);
                if y_max > py0 && y_min < py1 {
                    // Above-text images and ambiguous drawing order require a full render.
                    if idx >= edited? || emitted != 0 {
                        return None;
                    }
                    layered = true;
                }
            }
            b"BT" => {
                state.in_text = true;
                state.tm = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
                state.tlm = state.tm;
            }
            b"ET" => state.in_text = false,
            b"Tm" => {
                let nums = parse_trailing_nums::<6>(stmt.raw, stmt.op)?;
                state.tm = nums;
                state.tlm = nums;
            }
            b"Td" => {
                let [tx, ty] = parse_trailing_nums::<2>(stmt.raw, stmt.op)?;
                state.tlm = mat_mul([1.0, 0.0, 0.0, 1.0, tx, ty], state.tlm);
                state.tm = state.tlm;
            }
            b"TD" => {
                let [tx, ty] = parse_trailing_nums::<2>(stmt.raw, stmt.op)?;
                state.leading = -ty;
                state.tlm = mat_mul([1.0, 0.0, 0.0, 1.0, tx, ty], state.tlm);
                state.tm = state.tlm;
            }
            b"T*" => {
                state.tlm = mat_mul([1.0, 0.0, 0.0, 1.0, 0.0, -state.leading], state.tlm);
                state.tm = state.tlm;
            }
            b"TL" => {
                let [tl] = parse_trailing_nums::<1>(stmt.raw, stmt.op)?;
                state.leading = tl;
            }
            b"Tf" => {
                let [fs] = parse_trailing_nums::<1>(stmt.raw, stmt.op)?;
                state.font_size = fs;
                extras.font_raw = Some(stmt.raw);
            }
            b"Ts" => {
                let [ts] = parse_trailing_nums::<1>(stmt.raw, stmt.op)?;
                state.rise = ts;
                extras.ts_raw = Some(stmt.raw);
            }
            b"Tw" => extras.tw_raw = Some(stmt.raw),
            b"Tc" => extras.tc_raw = Some(stmt.raw),
            b"Tz" => extras.tz_raw = Some(stmt.raw),
            b"Tr" => {
                let [mode] = parse_trailing_nums::<1>(stmt.raw, stmt.op)?;
                let mode_i = mode.round() as i64;
                extras.tr_strokes =
                    (mode - mode_i as f64).abs() > 1e-9 || matches!(mode_i, 1 | 2 | 5 | 6);
                extras.tr_raw = Some(stmt.raw);
            }
            b"rg" | b"g" | b"k" => extras.color_raw = Some(stmt.raw),
            b"Tj" | b"TJ" | b"'" | b"\"" => {
                if matches!(stmt.op, b"'" | b"\"") {
                    state.tlm = mat_mul([1.0, 0.0, 0.0, 1.0, 0.0, -state.leading], state.tlm);
                    state.tm = state.tlm;
                }
                let trm = mat_mul(state.tm, state.ctm);
                if !horizontal_text(trm, base_transform) {
                    return None;
                }
                let fs = state.font_size.abs().max(8.0);
                let a = transform_y(trm, base_transform, 0.0, state.rise - fs * 0.22);
                let b = transform_y(trm, base_transform, 0.0, state.rise + fs * 0.85);
                let y_min = a.min(b) - 0.5;
                let y_max = a.max(b) + 0.5;
                if y_max >= py0 && y_min <= py1 {
                    if !state.in_text || matches!(stmt.op, b"'" | b"\"") || extras.tr_strokes {
                        return None;
                    }
                    if edited == Some(idx) {
                        saw_edit = true;
                    } else if layered {
                        if saw_edit {
                            return None;
                        }
                        continue;
                    }
                    let fraw = extras.font_raw?;
                    let fname = parse_font_name(fraw)?;
                    if !fonts.iter().any(|f| f == &fname) {
                        fonts.push(fname);
                    }
                    // Restore default graphics and text state between reconstructed runs.
                    let block_start = stream.len();
                    stream.extend_from_slice(b"q\nBT\n");
                    if let Some(c) = extras.color_raw {
                        stream.extend_from_slice(c);
                        stream.push(b'\n');
                    }
                    for opt in [
                        extras.tw_raw,
                        extras.tc_raw,
                        extras.tz_raw,
                        extras.tr_raw,
                        extras.ts_raw,
                    ]
                    .into_iter()
                    .flatten()
                    {
                        stream.extend_from_slice(opt);
                        stream.push(b'\n');
                    }
                    stream.extend_from_slice(fraw);
                    stream.push(b'\n');
                    let setup_end = stream.len();
                    stream.extend_from_slice(
                        format!(
                            "{:.6} {:.6} {:.6} {:.6} {:.6} {:.6} Tm\n",
                            trm[0], trm[1], trm[2], trm[3], trm[4], trm[5]
                        )
                        .as_bytes(),
                    );
                    stream.extend_from_slice(stmt.raw);
                    stream.extend_from_slice(b"\nET\nQ\n");
                    let block_end = stream.len();
                    if edited == Some(idx) {
                        edited_block = Some(block_start..block_end);
                        edited_setup = Some(block_start..setup_end);
                        edited_trm = Some(trm);
                    }
                    emitted += 1;
                }
            }
            b"RG" | b"G" | b"K" => {}
            _ => return None,
        }
    }
    if (edited.is_some() && !saw_edit) || emitted == 0 || fonts.is_empty() || !stack.is_empty() {
        return None;
    }
    Some((
        MiniPatch {
            stream,
            fonts,
            edited_block,
            edited_setup,
            edited_trm,
        },
        layered,
    ))
}

fn parse_font_name(raw: &[u8]) -> Option<Vec<u8>> {
    let start = raw.iter().position(|&b| b == b'/')? + 1;
    let end = start
        + raw[start..]
            .iter()
            .position(|&b| is_pdf_ws(b) || is_pdf_delim(b))
            .unwrap_or(raw.len() - start);
    (end > start).then(|| raw[start..end].to_vec())
}

fn parse_do_xobject_name(raw: &[u8]) -> Option<Vec<u8>> {
    let arg = raw.strip_suffix(b"Do")?.trim_ascii();
    let name = arg.strip_prefix(b"/")?;
    if name.is_empty() || name.iter().any(|&b| is_pdf_ws(b) || is_pdf_delim(b)) {
        return None;
    }
    Some(name.to_vec())
}

/// Assemble a minimal single-page PDF containing only the fonts referenced by
/// `patch` (with their indirect object closures) and `patch.stream`.
fn build_mini_pdf(pdf: &Pdf, page: &Page<'_>, patch: &MiniPatch) -> Option<(Arc<Vec<u8>>, usize)> {
    let page_dict = page.raw();
    let media_box = page_dict
        .get_raw::<Object<'_>>(b"MediaBox")
        .or_else(|| inherited_dict_raw(pdf, page_dict, b"MediaBox"))?;
    let crop_box = page_dict
        .get_raw::<Object<'_>>(b"CropBox")
        .or_else(|| inherited_dict_raw(pdf, page_dict, b"CropBox"));
    let resources = page_dict
        .get::<Dict<'_>>(b"Resources")
        .or_else(|| inherited_dict(pdf, page_dict, b"Resources"))?;
    let font_dict = resources.get::<Dict<'_>>(b"Font")?;

    let mut id_map: std::collections::HashMap<ObjRef, u32> = std::collections::HashMap::new();
    let mut serialized: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut next_id = 5u32;

    fn copy_obj_closure(
        pdf: &Pdf,
        obj_ref: ObjRef,
        id_map: &mut std::collections::HashMap<ObjRef, u32>,
        serialized: &mut Vec<(u32, Vec<u8>)>,
        next_id: &mut u32,
        depth: usize,
    ) -> Option<u32> {
        if let Some(&mapped) = id_map.get(&obj_ref) {
            return Some(mapped);
        }
        if depth > 12 || serialized.len() >= 32 {
            return None;
        }
        let new_id = *next_id;
        *next_id += 1;
        id_map.insert(obj_ref, new_id);
        let obj = pdf.xref().get::<Object<'_>>(obj_ref.into())?;
        let bytes = match obj {
            Object::Dict(d) => {
                rewrite_raw_refs(pdf, d.data(), id_map, serialized, next_id, depth + 1)?
            }
            Object::Array(a) => {
                rewrite_raw_refs(pdf, a.data(), id_map, serialized, next_id, depth + 1)?
            }
            Object::Stream(s) => {
                let d_bytes =
                    rewrite_raw_refs(pdf, s.dict().data(), id_map, serialized, next_id, depth + 1)?;
                let raw = s.raw_data();
                let mut buf = Vec::with_capacity(d_bytes.len() + raw.len() + 24);
                buf.extend_from_slice(&d_bytes);
                buf.extend_from_slice(b"\nstream\n");
                buf.extend_from_slice(&raw);
                buf.extend_from_slice(b"\nendstream");
                buf
            }
            _ => return None,
        };
        serialized.push((new_id, bytes));
        Some(new_id)
    }

    // Rewrite indirect `N G R` references in raw PDF dict/array bytes while
    // copying all primitives, strings, names, and numbers verbatim.
    fn rewrite_raw_refs(
        pdf: &Pdf,
        data: &[u8],
        id_map: &mut std::collections::HashMap<ObjRef, u32>,
        serialized: &mut Vec<(u32, Vec<u8>)>,
        next_id: &mut u32,
        depth: usize,
    ) -> Option<Vec<u8>> {
        if !data.contains(&b'R') {
            return Some(data.to_vec());
        }
        let mut out = Vec::with_capacity(data.len() + 16);
        let mut i = 0usize;
        while i < data.len() {
            let b = data[i];
            if is_pdf_ws(b) {
                out.push(b);
                i += 1;
            } else if b == b'%' {
                let start = i;
                while i < data.len() && data[i] != b'\n' && data[i] != b'\r' {
                    i += 1;
                }
                out.extend_from_slice(&data[start..i]);
            } else if b == b'(' {
                let end = skip_literal_string(data, i)?;
                out.extend_from_slice(&data[i..end]);
                i = end;
            } else if b == b'<' && data.get(i + 1) != Some(&b'<') {
                let end = skip_hex_string(data, i)?;
                out.extend_from_slice(&data[i..end]);
                i = end;
            } else if b == b'/' {
                let end = skip_name(data, i);
                out.extend_from_slice(&data[i..end]);
                i = end;
            } else if b.is_ascii_digit() {
                let n_end = skip_word(data, i);
                let g_start = skip_ws_and_comments(data, n_end);
                if g_start < data.len() && data[g_start].is_ascii_digit() {
                    let g_end = skip_word(data, g_start);
                    let r_start = skip_ws_and_comments(data, g_end);
                    if data.get(r_start) == Some(&b'R')
                        && data
                            .get(r_start + 1)
                            .is_none_or(|&c| is_pdf_ws(c) || is_pdf_delim(c))
                    {
                        let obj_num = std::str::from_utf8(&data[i..n_end])
                            .ok()?
                            .parse::<u32>()
                            .ok()?;
                        let gen_num = std::str::from_utf8(&data[g_start..g_end])
                            .ok()?
                            .parse::<i32>()
                            .ok()?;
                        let mapped = copy_obj_closure(
                            pdf,
                            ObjRef::new(obj_num, gen_num),
                            id_map,
                            serialized,
                            next_id,
                            depth,
                        )?;
                        out.extend_from_slice(format!("{mapped} 0 R").as_bytes());
                        i = r_start + 1;
                        continue;
                    }
                }
                out.extend_from_slice(&data[i..n_end]);
                i = n_end;
            } else {
                out.push(b);
                i += 1;
            }
        }
        Some(out)
    }

    let mut font_res = Vec::with_capacity(64);
    font_res.extend_from_slice(b"<< ");
    for fname in &patch.fonts {
        let entry = font_dict.get_raw::<Object<'_>>(fname)?;
        match entry {
            MaybeRef::Ref(r) => {
                let mapped =
                    copy_obj_closure(pdf, r, &mut id_map, &mut serialized, &mut next_id, 0)?;
                font_res.push(b'/');
                font_res.extend_from_slice(fname);
                font_res.extend_from_slice(format!(" {mapped} 0 R ").as_bytes());
            }
            MaybeRef::NotRef(Object::Dict(fd)) => {
                let rewritten = rewrite_raw_refs(
                    pdf,
                    fd.data(),
                    &mut id_map,
                    &mut serialized,
                    &mut next_id,
                    0,
                )?;
                font_res.push(b'/');
                font_res.extend_from_slice(fname);
                font_res.push(b' ');
                font_res.extend_from_slice(&rewritten);
                font_res.push(b' ');
            }
            _ => return None,
        }
    }
    font_res.extend_from_slice(b">>");

    let MaybeRef::NotRef(Object::Array(mb)) = media_box else {
        return None;
    };
    let mut page_body = Vec::with_capacity(256);
    page_body.extend_from_slice(b"<< /Type /Page /Parent 2 0 R /MediaBox ");
    page_body.extend_from_slice(mb.data());
    if let Some(MaybeRef::NotRef(Object::Array(cb))) = crop_box {
        page_body.extend_from_slice(b" /CropBox ");
        page_body.extend_from_slice(cb.data());
    }
    if let Some(uu_obj) = page_dict
        .get_raw::<Object<'_>>(b"UserUnit")
        .or_else(|| inherited_dict_raw(pdf, page_dict, b"UserUnit"))
    {
        let uu = match uu_obj {
            MaybeRef::NotRef(Object::Number(n)) => n.as_f64(),
            MaybeRef::Ref(r) => match pdf.xref().get::<Object<'_>>(r.into())? {
                Object::Number(n) => n.as_f64(),
                _ => return None,
            },
            _ => return None,
        };
        if !uu.is_finite() || (uu - 1.0).abs() > 1e-6 {
            return None;
        }
    }
    if let Some(rot_obj) = page_dict
        .get_raw::<Object<'_>>(b"Rotate")
        .or_else(|| inherited_dict_raw(pdf, page_dict, b"Rotate"))
    {
        let rot_num = match rot_obj {
            MaybeRef::NotRef(Object::Number(n)) => n,
            MaybeRef::Ref(r) => match pdf.xref().get::<Object<'_>>(r.into())? {
                Object::Number(n) => n,
                _ => return None,
            },
            _ => return None,
        };
        page_body.extend_from_slice(format!(" /Rotate {}", rot_num.as_i64()).as_bytes());
    }
    page_body.extend_from_slice(b" /Resources << /Font ");
    page_body.extend_from_slice(&font_res);
    page_body.extend_from_slice(b" >> /Contents 4 0 R >>");

    serialized.sort_by_key(|(id, _)| *id);
    let total_objs = next_id as usize;
    let mut offsets = vec![0usize; total_objs];
    let mut out = Vec::with_capacity(patch.stream.len() + 1024);
    out.extend_from_slice(b"%PDF-1.4\n");

    let write_obj = |out: &mut Vec<u8>, offsets: &mut [usize], id: u32, body: &[u8]| {
        offsets[id as usize] = out.len();
        out.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    };
    write_obj(
        &mut out,
        &mut offsets,
        1,
        b"<< /Type /Catalog /Pages 2 0 R >>",
    );
    write_obj(
        &mut out,
        &mut offsets,
        2,
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
    );
    write_obj(&mut out, &mut offsets, 3, &page_body);
    // Record the actual slot while writing the dictionary. Text literals
    // in the stream can themselves contain dictionary-like byte sequences.
    offsets[4] = out.len();
    out.extend_from_slice(b"4 0 obj\n<< /Length ");
    let len_pos = out.len();
    out.extend_from_slice(format!("{:>10} >>\nstream\n", patch.stream.len()).as_bytes());
    out.extend_from_slice(&patch.stream);
    out.extend_from_slice(b"endstream\nendobj\n");
    for (id, body) in &serialized {
        write_obj(&mut out, &mut offsets, *id, body);
    }
    let xref_pos = out.len();
    out.extend_from_slice(format!("xref\n0 {total_objs}\n0000000000 65535 f \n").as_bytes());
    for &off in &offsets[1..] {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size {total_objs} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n")
            .as_bytes(),
    );
    Some((Arc::new(out), len_pos))
}

fn inherited_dict_raw<'a>(
    pdf: &'a Pdf,
    dict: &Dict<'a>,
    key: &[u8],
) -> Option<MaybeRef<Object<'a>>> {
    let mut cur = dict.get_raw::<Object<'_>>(b"Parent");
    for _ in 0..16 {
        let Some(MaybeRef::Ref(r)) = cur else {
            break;
        };
        let parent = pdf.xref().get::<Dict<'_>>(r.into())?;
        if let Some(val) = parent.get_raw::<Object<'_>>(key) {
            return Some(val);
        }
        cur = parent.get_raw::<Object<'_>>(b"Parent");
    }
    None
}

fn inherited_dict<'a>(pdf: &'a Pdf, dict: &Dict<'a>, key: &[u8]) -> Option<Dict<'a>> {
    let mut cur = dict.get_raw::<Object<'_>>(b"Parent");
    for _ in 0..16 {
        let Some(MaybeRef::Ref(r)) = cur else {
            break;
        };
        let parent = pdf.xref().get::<Dict<'_>>(r.into())?;
        if let Some(val) = parent.get::<Dict<'_>>(key) {
            return Some(val);
        }
        cur = parent.get_raw::<Object<'_>>(b"Parent");
    }
    None
}

#[derive(Clone, Copy)]
struct Stmt<'a> {
    raw: &'a [u8],
    op: &'a [u8],
}

/// Split a decoded PDF content stream into complete `(operands..., operator)`
/// slices, respecting PDF strings, hex strings, arrays, dicts, and comments.
fn split_content_statements(data: &[u8]) -> Option<Vec<Stmt<'_>>> {
    let mut stmts = Vec::new();
    let mut i = 0usize;
    let mut stmt_start: Option<usize> = None;
    while i < data.len() {
        i = skip_ws_and_comments(data, i);
        if i >= data.len() {
            break;
        }
        let b = data[i];
        let tok_start = i;
        if stmt_start.is_none() {
            stmt_start = Some(tok_start);
        }
        let tok_end = match b {
            b'/' => skip_name(data, i),
            b'(' => skip_literal_string(data, i)?,
            b'<' if data.get(i + 1) == Some(&b'<') => skip_dict(data, i, 0)?,
            b'<' => skip_hex_string(data, i)?,
            b'[' => skip_array(data, i, 0)?,
            b')' | b'>' | b']' => return None,
            _ => skip_word(data, i),
        };
        let token = &data[tok_start..tok_end];
        let is_operator = !matches!(b, b'/' | b'(' | b'<' | b'[' | b'-' | b'+' | b'.')
            && !b.is_ascii_digit()
            && !matches!(token, b"true" | b"false" | b"null");
        if is_operator {
            // Inline images (`BI ... ID ... EI`) cannot be tokenized safely.
            if matches!(token, b"BI" | b"ID" | b"EI") {
                return None;
            }
            let start = stmt_start.take().unwrap_or(tok_start);
            stmts.push(Stmt {
                raw: data[start..tok_end].trim_ascii(),
                op: token,
            });
        }
        i = tok_end;
    }
    if stmt_start.is_some() {
        return None;
    }
    Some(stmts)
}

#[derive(Clone, Copy, PartialEq)]
struct GState {
    ctm: [f64; 6],
    tm: [f64; 6],
    tlm: [f64; 6],
    leading: f64,
    font_size: f64,
    rise: f64,
    in_text: bool,
}

impl Default for GState {
    fn default() -> Self {
        Self {
            ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            tm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            tlm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            leading: 0.0,
            font_size: 12.0,
            rise: 0.0,
            in_text: false,
        }
    }
}

fn mat_mul(a: [f64; 6], b: [f64; 6]) -> [f64; 6] {
    // PDF row-vector convention: [x y 1] * M_a * M_b
    [
        a[0] * b[0] + a[1] * b[2],
        a[0] * b[1] + a[1] * b[3],
        a[2] * b[0] + a[3] * b[2],
        a[2] * b[1] + a[3] * b[3],
        a[4] * b[0] + a[5] * b[2] + b[4],
        a[4] * b[1] + a[5] * b[3] + b[5],
    ]
}

fn horizontal_text(m: [f64; 6], base: Affine) -> bool {
    let c = base.as_coeffs();
    (c[1] * m[0] + c[3] * m[1]).abs() < 1e-12
}

fn transform_y(m: [f64; 6], base: Affine, x: f64, y: f64) -> f64 {
    let px = m[0] * x + m[2] * y + m[4];
    let py = m[1] * x + m[3] * y + m[5];
    (base * kurbo_point(px, py)).y
}

#[inline]
fn kurbo_point(x: f64, y: f64) -> hayro::kurbo::Point {
    hayro::kurbo::Point::new(x, y)
}

fn trace_dirty_range(
    stmts: &[Stmt<'_>],
    mid_start: usize,
    mid_end: usize,
    base_transform: Affine,
    dirty_ranges: &mut Vec<(f64, f64)>,
) -> Option<(GState, Vec<GState>)> {
    let mut state = GState::default();
    let mut stack: Vec<GState> = Vec::new();
    if mid_end == 0 {
        return Some((state, stack));
    }
    let mark_text = |st: &GState, out: &mut Vec<(f64, f64)>| {
        let trm = mat_mul(st.tm, st.ctm);
        if !horizontal_text(trm, base_transform) {
            return None;
        }
        let fs = st.font_size.abs().max(8.0);
        // Tight vertical envelope covering standard Latin descenders, ascenders,
        // and antialiasing fringes without spilling into adjacent image blocks.
        let y_lo = st.rise - fs * 0.22;
        let y_hi = st.rise + fs * 0.85;
        let a = transform_y(trm, base_transform, 0.0, y_lo);
        let b = transform_y(trm, base_transform, 0.0, y_hi);
        out.push((a.min(b) - 0.5, a.max(b) + 0.5));
        Some(())
    };
    for (idx, stmt) in stmts.iter().enumerate() {
        let in_mid = idx >= mid_start && idx < mid_end;
        if in_mid {
            match stmt.op {
                b"Tj" | b"TJ" | b"'" | b"\"" => {
                    if !state.in_text {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        match stmt.op {
            b"q" => {
                stack.push(state);
            }
            b"Q" => {
                if let Some(prev) = stack.pop() {
                    let in_text = state.in_text;
                    state = prev;
                    state.in_text = in_text;
                }
            }
            b"cm" => {
                let nums = parse_trailing_nums::<6>(stmt.raw, stmt.op)?;
                state.ctm = mat_mul(nums, state.ctm);
            }
            b"BT" => {
                state.in_text = true;
                state.tm = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
                state.tlm = state.tm;
            }
            b"ET" => {
                state.in_text = false;
            }
            b"Tm" => {
                let nums = parse_trailing_nums::<6>(stmt.raw, stmt.op)?;
                state.tm = nums;
                state.tlm = nums;
            }
            b"Td" => {
                let [tx, ty] = parse_trailing_nums::<2>(stmt.raw, stmt.op)?;
                state.tlm = mat_mul([1.0, 0.0, 0.0, 1.0, tx, ty], state.tlm);
                state.tm = state.tlm;
            }
            b"TD" => {
                let [tx, ty] = parse_trailing_nums::<2>(stmt.raw, stmt.op)?;
                state.leading = -ty;
                state.tlm = mat_mul([1.0, 0.0, 0.0, 1.0, tx, ty], state.tlm);
                state.tm = state.tlm;
            }
            b"T*" => {
                state.tlm = mat_mul([1.0, 0.0, 0.0, 1.0, 0.0, -state.leading], state.tlm);
                state.tm = state.tlm;
            }
            b"TL" => {
                let [tl] = parse_trailing_nums::<1>(stmt.raw, stmt.op)?;
                state.leading = tl;
            }
            b"Ts" => {
                let [ts] = parse_trailing_nums::<1>(stmt.raw, stmt.op)?;
                state.rise = ts;
            }
            b"Tf" => {
                let [fs] = parse_trailing_nums::<1>(stmt.raw, stmt.op)?;
                state.font_size = fs;
            }
            b"'" | b"\"" => {
                state.tlm = mat_mul([1.0, 0.0, 0.0, 1.0, 0.0, -state.leading], state.tlm);
                state.tm = state.tlm;
                if in_mid {
                    mark_text(&state, dirty_ranges)?;
                }
            }
            b"Tj" | b"TJ" if in_mid => {
                mark_text(&state, dirty_ranges)?;
            }
            _ => {}
        }
        // Once we finish scanning the changed middle, return the state so the
        // caller can confirm the unchanged suffix begins identically.
        if idx + 1 >= mid_end {
            return Some((state, stack));
        }
    }
    Some((state, stack))
}

fn parse_trailing_nums<const N: usize>(raw: &[u8], op: &[u8]) -> Option<[f64; N]> {
    let args = raw.strip_suffix(op)?.trim_ascii();
    let mut out = [0.0f64; N];
    let mut found = 0usize;
    for tok in args.split(|b| is_pdf_ws(*b)).rev() {
        if tok.is_empty() {
            continue;
        }
        let s = std::str::from_utf8(tok).ok()?;
        let val = s.parse::<f64>().ok()?;
        out[N - 1 - found] = val;
        found += 1;
        if found == N {
            return Some(out);
        }
    }
    None
}

#[inline]
fn is_pdf_ws(b: u8) -> bool {
    matches!(b, 0 | 9 | 10 | 12 | 13 | 32)
}

#[inline]
fn is_pdf_delim(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

fn skip_ws_and_comments(data: &[u8], mut i: usize) -> usize {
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

fn skip_name(data: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < data.len() && !is_pdf_ws(data[i]) && !is_pdf_delim(data[i]) {
        i += 1;
    }
    i
}

fn skip_word(data: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < data.len() && !is_pdf_ws(data[i]) && !is_pdf_delim(data[i]) {
        i += 1;
    }
    i
}

fn skip_literal_string(data: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    let mut depth = 1usize;
    while i < data.len() {
        match data[i] {
            b'\\' => i += 2,
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn skip_hex_string(data: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    while i < data.len() {
        if data[i] == b'>' {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

const MAX_SYNTAX_DEPTH: usize = 64;

fn skip_array(data: &[u8], start: usize, depth: usize) -> Option<usize> {
    if depth > MAX_SYNTAX_DEPTH {
        return None;
    }
    let mut i = start + 1;
    while i < data.len() {
        i = skip_ws_and_comments(data, i);
        let &b = data.get(i)?;
        match b {
            b']' => return Some(i + 1),
            b'[' => i = skip_array(data, i, depth + 1)?,
            b'(' => i = skip_literal_string(data, i)?,
            b'<' if data.get(i + 1) == Some(&b'<') => i = skip_dict(data, i, depth + 1)?,
            b'<' => i = skip_hex_string(data, i)?,
            b'/' => i = skip_name(data, i),
            b')' | b'>' => return None,
            _ => i = skip_word(data, i),
        }
    }
    None
}

fn skip_dict(data: &[u8], start: usize, depth: usize) -> Option<usize> {
    if depth > MAX_SYNTAX_DEPTH {
        return None;
    }
    let mut i = start + 2;
    while i < data.len() {
        i = skip_ws_and_comments(data, i);
        if data.get(i) == Some(&b'>') && data.get(i + 1) == Some(&b'>') {
            return Some(i + 2);
        }
        let &b = data.get(i)?;
        match b {
            b'(' => i = skip_literal_string(data, i)?,
            b'<' if data.get(i + 1) == Some(&b'<') => i = skip_dict(data, i, depth + 1)?,
            b'<' => i = skip_hex_string(data, i)?,
            b'[' => i = skip_array(data, i, depth + 1)?,
            b'/' => i = skip_name(data, i),
            b')' | b'>' | b']' => return None,
            _ => i = skip_word(data, i),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf_test_fixture;

    fn make_pdf(page0_stream: &str, page1_stream: &str, font_name: &str) -> Arc<Vec<u8>> {
        let rect = "q 0.2 0.4 0.7 rg 40 200 120 80 re f Q\n";
        let s0 = format!("{rect}{page0_stream}");
        let objects: [String; 7] = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 450] /Resources << /Font << /F1 7 0 R >> >> /Contents 5 0 R >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 450] /Resources << /Font << /F1 7 0 R >> >> /Contents 6 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{s0}endstream", s0.len()),
            format!(
                "<< /Length {} >>\nstream\n{page1_stream}endstream",
                page1_stream.len()
            ),
            format!("<< /Type /Font /Subtype /Type1 /BaseFont /{font_name} >>"),
        ];
        Arc::new(pdf_test_fixture::document(&objects))
    }

    fn strip_inner_bytes(strip: &PageStrip, pixel_width: u32) -> Vec<u8> {
        let pad = STRIP_PAD_PX as usize;
        let pad_bytes = pad * 4;
        let inner_row_bytes = pixel_width as usize * 4;
        let padded_row_bytes = (pixel_width as usize + 2 * pad) * 4;
        let src = strip.image.as_bytes(0).expect("strip bytes");
        assert_eq!(
            src.len(),
            padded_row_bytes * (strip.height_px as usize + 2 * pad),
            "strip image must include 1px edge-clamp padding"
        );
        // Verify duplicated edge pixels on all four sides and corners.
        assert_eq!(
            &src[..padded_row_bytes],
            &src[pad * padded_row_bytes..(pad + 1) * padded_row_bytes],
            "top pad row must duplicate row 0"
        );
        let last_inner = (strip.height_px as usize + pad - 1) * padded_row_bytes;
        let bottom_pad = (strip.height_px as usize + pad) * padded_row_bytes;
        assert_eq!(
            &src[bottom_pad..bottom_pad + padded_row_bytes],
            &src[last_inner..last_inner + padded_row_bytes],
            "bottom pad row must duplicate final inner row"
        );
        let mut inner = Vec::with_capacity(inner_row_bytes * strip.height_px as usize);
        for r in 0..strip.height_px as usize {
            let row_start = (r + pad) * padded_row_bytes;
            let row = &src[row_start..row_start + padded_row_bytes];
            assert_eq!(
                &row[..4],
                &row[pad_bytes..pad_bytes + 4],
                "left pad mismatch"
            );
            let right_inner = pad_bytes + inner_row_bytes - 4;
            let right_pad = pad_bytes + inner_row_bytes;
            assert_eq!(
                &row[right_pad..right_pad + 4],
                &row[right_inner..right_inner + 4],
                "right pad mismatch"
            );
            inner.extend_from_slice(&row[pad_bytes..pad_bytes + inner_row_bytes]);
        }
        inner
    }

    fn stitch_strips(page: &IncrementalPage) -> Vec<u8> {
        let ranges = compute_strip_ranges(page.pixel_height);
        let mut out = vec![0u8; (page.pixel_width * page.pixel_height * 4) as usize];
        let row_bytes = page.pixel_width as usize * 4;
        for (strip, (y_px, h_px)) in page.strips.iter().zip(ranges) {
            assert_eq!((strip.y_px, strip.height_px), (y_px, h_px));
            let inner = strip_inner_bytes(strip, page.pixel_width);
            let dst_start = y_px as usize * row_bytes;
            let dst_end = dst_start + h_px as usize * row_bytes;
            out[dst_start..dst_end].copy_from_slice(&inner);
        }
        out
    }

    fn assert_matches_full(bytes: Arc<Vec<u8>>, page: &IncrementalPage, req: PageRequest) {
        let full = render_full_page_for_test(bytes, req).expect("full render");
        let stitched = stitch_strips(page);
        let full_bytes = full.image.as_bytes(0).expect("full bytes");
        assert_eq!(stitched.len(), full_bytes.len());
        if stitched != full_bytes {
            let mut max_diff = 0u8;
            let mut diffs = 0usize;
            for (&a, &b) in stitched.iter().zip(full_bytes.iter()) {
                let d = a.abs_diff(b);
                if d > 0 {
                    max_diff = max_diff.max(d);
                    diffs += 1;
                }
            }
            panic!("incremental strips differ from full render: diffs={diffs} max_diff={max_diff}");
        }
    }

    fn req(index: u32) -> PageRequest {
        PageRequest {
            index,
            width: Some(300.),
            height: None,
            display_scale: 1.,
            pixel_budget: refract_native::pdf_raster::MAX_RASTER_PIXELS,
        }
    }

    #[test]
    fn single_line_edit_reuses_unchanged_strips_and_matches_full_render() {
        let pdf_a = make_pdf(
            "BT\n/F1 12 Tf\n1 0 0 1 30 390 Tm\n(Header line) Tj\n1 0 0 1 30 220 Tm\n(Typing a) Tj\n1 0 0 1 30 80 Tm\n(Footer line) Tj\nET\n",
            "BT /F1 12 Tf 30 390 Td (Page two) Tj ET\n",
            "Helvetica",
        );
        let pdf_b = make_pdf(
            "BT\n/F1 12 Tf\n1 0 0 1 30 390 Tm\n(Header line) Tj\n1 0 0 1 30 220 Tm\n(Typing ab) Tj\n1 0 0 1 30 80 Tm\n(Footer line) Tj\nET\n",
            "BT /F1 12 Tf 30 390 Td (Page two) Tj ET\n",
            "Helvetica",
        );
        let r = req(0);
        let first = update_live_document(
            Arc::new(RetainedPdf::Bytes(pdf_a.clone())),
            LiveSnapshot {
                page_index: 0,
                request: r,
                previous: None,
            },
            1,
        )
        .unwrap()
        .unwrap();
        assert_matches_full(pdf_a, &first.page, r);

        let second = update_live_document(
            Arc::new(RetainedPdf::Bytes(pdf_b.clone())),
            LiveSnapshot {
                page_index: 0,
                request: r,
                previous: Some(first.page.clone()),
            },
            2,
        )
        .unwrap()
        .unwrap();
        assert!(
            second.dirty_strips >= 1 && second.dirty_strips <= 2,
            "expected 1-2 dirty strips, got {} (reused {})",
            second.dirty_strips,
            second.reused_strips
        );
        assert!(second.reused_strips > 0);
        assert_matches_full(pdf_b, &second.page, r);
    }

    #[test]
    fn unchanged_page_reuses_all_strips_when_other_page_changes() {
        let pdf_a = make_pdf(
            "BT /F1 12 Tf 1 0 0 1 30 390 Tm (Stable page) Tj ET\n",
            "BT /F1 12 Tf 30 390 Td (Edit one) Tj ET\n",
            "Helvetica",
        );
        let pdf_b = make_pdf(
            "BT /F1 12 Tf 1 0 0 1 30 390 Tm (Stable page) Tj ET\n",
            "BT /F1 12 Tf 30 390 Td (Edit two) Tj ET\n",
            "Helvetica",
        );
        let r = req(0);
        let first = update_live_document(
            Arc::new(RetainedPdf::Bytes(pdf_a)),
            LiveSnapshot {
                page_index: 0,
                request: r,
                previous: None,
            },
            1,
        )
        .unwrap()
        .unwrap();
        let second = update_live_document(
            Arc::new(RetainedPdf::Bytes(pdf_b.clone())),
            LiveSnapshot {
                page_index: 0,
                request: r,
                previous: Some(first.page),
            },
            2,
        )
        .unwrap()
        .unwrap();
        assert_eq!(second.dirty_strips, 0);
        assert_eq!(second.reused_strips, second.page.strips.len());
        assert_matches_full(pdf_b, &second.page, r);
    }

    #[test]
    fn resource_or_position_change_falls_back_cleanly_and_matches_full_render() {
        let pdf_a = make_pdf(
            "BT\n/F1 12 Tf\n1 0 0 1 30 390 Tm\n(Line one) Tj\n0 -20 Td\n(Line two) Tj\nET\n",
            "BT /F1 12 Tf 30 390 Td (Two) Tj ET\n",
            "Helvetica",
        );
        let pdf_shifted = make_pdf(
            "BT\n/F1 12 Tf\n1 0 0 1 30 390 Tm\n(Line one) Tj\n0 -40 Td\n(Line two) Tj\nET\n",
            "BT /F1 12 Tf 30 390 Td (Two) Tj ET\n",
            "Helvetica",
        );
        let pdf_font = make_pdf(
            "BT\n/F1 12 Tf\n1 0 0 1 30 390 Tm\n(Line one) Tj\n0 -40 Td\n(Line two) Tj\nET\n",
            "BT /F1 12 Tf 30 390 Td (Two) Tj ET\n",
            "Courier",
        );
        let r = req(0);
        let first = update_live_document(
            Arc::new(RetainedPdf::Bytes(pdf_a)),
            LiveSnapshot {
                page_index: 0,
                request: r,
                previous: None,
            },
            1,
        )
        .unwrap()
        .unwrap();
        let shifted = update_live_document(
            Arc::new(RetainedPdf::Bytes(pdf_shifted.clone())),
            LiveSnapshot {
                page_index: 0,
                request: r,
                previous: Some(first.page),
            },
            2,
        )
        .unwrap()
        .unwrap();
        assert_matches_full(pdf_shifted, &shifted.page, r);

        let font_changed = update_live_document(
            Arc::new(RetainedPdf::Bytes(pdf_font.clone())),
            LiveSnapshot {
                page_index: 0,
                request: r,
                previous: Some(shifted.page),
            },
            3,
        )
        .unwrap()
        .unwrap();
        assert_matches_full(pdf_font, &font_changed.page, r);
    }

    #[test]
    fn mini_patch_skips_non_overlapping_image_xobject_and_matches_full_render() {
        // 1x1 RGB JPEG-free raw image XObject placed far below the edited text line.
        let img_pixels = b"\xff\x00\x00\x00\xff\x00\x00\x00\xff\xff\xff\x00";
        let make_img_pdf = |line: &str| {
            let s0 = format!(
                "q 120 0 0 80 40 60 cm /Im1 Do Q\nBT\n/F1 12 Tf\n0.1 0.2 0.6 rg\n0.25 Tw\n1 0 0 1 30 390 Tm\n(Header) Tj\n1 0 0 1 30 310 Tm\n({line}) Tj\nET\n"
            );
            let objects: [String; 7] = [
                "<< /Type /Catalog /Pages 2 0 R >>".into(),
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 450] /Resources << /Font << /F1 5 0 R >> /XObject << /Im1 6 0 R >> >> /Contents 4 0 R >>".into(),
                format!("<< /Length {} >>\nstream\n{s0}endstream", s0.len()),
                "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
                format!(
                    "<< /Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>\nstream\n{}endstream",
                    img_pixels.len(),
                    std::str::from_utf8(b"\x7f\x00\x00\x00\x7f\x00\x00\x00\x7f\x7f\x7f\x00").unwrap()
                ),
                "<< >>".into(),
            ];
            Arc::new(pdf_test_fixture::document(&objects))
        };
        let pdf_a = make_img_pdf("Typing a");
        let pdf_b = make_img_pdf("Typing ab");
        let parsed_a = Pdf::new(pdf_a.clone()).unwrap();
        let parsed_b = Pdf::new(pdf_b.clone()).unwrap();
        let pg_a = &parsed_a.pages()[0];
        let pg_b = &parsed_b.pages()[0];
        let tf = pg_b.initial_transform(true).to_kurbo();
        let ranges = compute_strip_ranges(450);
        let DirtyStrips::Mask(_, Some(_), Some(mini)) =
            compute_dirty_strips(&parsed_b, pg_a, pg_b, tf, &ranges, 450)
        else {
            panic!("expected mini-PDF patch for text line far from image");
        };
        assert!(!mini.fonts.is_empty());

        let r = req(0);
        let first = update_live_document(
            Arc::new(RetainedPdf::Bytes(pdf_a)),
            LiveSnapshot {
                page_index: 0,
                request: r,
                previous: None,
            },
            1,
        )
        .unwrap()
        .unwrap();
        let second = update_live_document(
            Arc::new(RetainedPdf::Bytes(pdf_b.clone())),
            LiveSnapshot {
                page_index: 0,
                request: r,
                previous: Some(first.page),
            },
            2,
        )
        .unwrap()
        .unwrap();
        assert_matches_full(pdf_b, &second.page, r);
    }

    #[test]
    fn rotated_lines_and_implicit_glyph_advances_fall_back() {
        let stmts =
            split_content_statements(b"BT /F1 12 Tf 30 390 Td (Hello) Tj (world) Tj ET").unwrap();
        assert!(extract_mini_patch(&stmts, None, Affine::IDENTITY, 0.0, 450.0).is_none());
        let rotated = Affine::rotate(std::f64::consts::FRAC_PI_2);
        assert!(trace_dirty_range(&stmts, 3, 4, rotated, &mut Vec::new()).is_none());
        assert!(trace_dirty_range(&stmts, 3, 4, Affine::IDENTITY, &mut Vec::new()).is_some());
    }

    #[test]
    fn mini_patch_rejects_form_xobject_and_deep_nesting_and_handles_rotate_userunit() {
        let make_form_pdf = |line: &str| {
            let s0 = format!(
                "q 1 0 0 1 0 0 cm /Fm1 Do Q\nBT\n/F1 12 Tf\n1 0 0 1 30 390 Tm\n({line}) Tj\nET\n"
            );
            let form_stream = "q 0 0 0 rg 20 385 100 10 re f Q\n";
            let objects: [String; 6] = [
                "<< /Type /Catalog /Pages 2 0 R >>".into(),
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 450] /Resources << /Font << /F1 5 0 R >> /XObject << /Fm1 6 0 R >> >> /Contents 4 0 R >>".into(),
                format!("<< /Length {} >>\nstream\n{s0}endstream", s0.len()),
                "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
                format!(
                    "<< /Type /XObject /Subtype /Form /BBox [0 0 300 450] /Length {} >>\nstream\n{form_stream}endstream",
                    form_stream.len()
                ),
            ];
            Arc::new(pdf_test_fixture::document(&objects))
        };
        let pdf_a = make_form_pdf("Typing a");
        let pdf_b = make_form_pdf("Typing ab");
        let parsed_a = Pdf::new(pdf_a).unwrap();
        let parsed_b = Pdf::new(pdf_b).unwrap();
        let pg_a = &parsed_a.pages()[0];
        let pg_b = &parsed_b.pages()[0];
        let tf = pg_b.initial_transform(true).to_kurbo();
        let ranges = compute_strip_ranges(450);
        let DirtyStrips::Mask(_, Some(_), None) =
            compute_dirty_strips(&parsed_b, pg_a, pg_b, tf, &ranges, 450)
        else {
            panic!("expected Form XObject to disable mini-PDF patch");
        };

        // Deeply nested arrays/dicts must be rejected cleanly without overflowing.
        let deep_arr = format!("{}{}", "[".repeat(80), "]".repeat(80));
        assert!(skip_array(deep_arr.as_bytes(), 0, 0).is_none());
        let deep_dict = format!("{}{}", "<< ".repeat(80), ">> ".repeat(80));
        assert!(skip_dict(deep_dict.as_bytes(), 0, 0).is_none());

        // Inherited /Rotate is preserved; UserUnit != 1.0 disables mini-PDF.
        let make_inherited_pdf = |extra_parent: &str, line: &str| {
            let s0 = format!("BT\n/F1 12 Tf\n1 0 0 1 30 390 Tm\n({line}) Tj\nET\n");
            let objects: [String; 5] = [
                "<< /Type /Catalog /Pages 2 0 R >>".into(),
                format!("<< /Type /Pages /Kids [3 0 R] /Count 1 {extra_parent} >>"),
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 450] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".into(),
                format!("<< /Length {} >>\nstream\n{s0}endstream", s0.len()),
                "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            ];
            Arc::new(pdf_test_fixture::document(&objects))
        };
        let rot_pdf = make_inherited_pdf("/Rotate 90", "Hello");
        let parsed_rot = Pdf::new(rot_pdf).unwrap();
        let patch = MiniPatch {
            stream: b"BT\n/F1 12 Tf\n1 0 0 1 30 390 Tm\n(Hello) Tj\nET\n".to_vec(),
            fonts: vec![b"F1".to_vec()],
            edited_block: None,
            edited_setup: None,
            edited_trm: None,
        };
        let (mini, _) = build_mini_pdf(&parsed_rot, &parsed_rot.pages()[0], &patch).unwrap();
        assert!(
            mini.windows(b"/Rotate 90".len())
                .any(|w| w == b"/Rotate 90"),
            "expected inherited /Rotate 90 in mini-PDF"
        );
        let uu_pdf = make_inherited_pdf("/UserUnit 2", "Hello");
        let parsed_uu = Pdf::new(uu_pdf).unwrap();
        assert!(build_mini_pdf(&parsed_uu, &parsed_uu.pages()[0], &patch).is_none());

        // Stroked text rendering mode disables mini-PDF patch on overlapping text.
        let tr_stmts =
            split_content_statements(b"BT /F1 12 Tf 1 Tr 1 0 0 1 30 390 Tm (Hi) Tj ET").unwrap();
        assert!(extract_mini_patch(&tr_stmts, None, tf, 0.0, 450.0).is_none());
    }

    #[test]
    fn cached_delta_keeps_length_like_text_and_restores_graphics_state() {
        for first_run in [
            "BT /F1 12 Tf 10 310 Td (<< /Length 1234567890) Tj ET",
            "q 1 0 0 rg BT /F1 12 Tf 10 310 Td (Red) Tj ET Q",
        ] {
            let make = |line: &str| {
                let body = format!("{first_run}\nBT /F1 12 Tf 180 310 Td ({line}) Tj ET\n");
                Arc::new(pdf_test_fixture::document(&[
                    "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
                    "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 450] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".into(),
                    format!("<< /Length {:>10} >>\nstream\n{body}endstream", body.len()),
                    "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
                ]))
            };
            let a = make("Black");
            let b = make("Black b");
            let c = make("Black longer");
            let r = req(0);
            let first = update_live_document(
                Arc::new(RetainedPdf::Bytes(a.clone())),
                LiveSnapshot {
                    page_index: 0,
                    request: r,
                    previous: None,
                },
                1,
            )
            .unwrap()
            .unwrap();
            let start = a.windows(5).position(|w| w == b"Black").unwrap();
            let hint = |prev_pdf, old_len, replacement: &str| refract_native::tex::PdfDeltaHint {
                prev_pdf,
                content_obj_id: 4,
                str_start: start,
                old_len,
                new_bytes: replacement.as_bytes().to_vec(),
            };
            let second = apply_delta_sync(
                &first.page,
                &first.sizes,
                b.clone(),
                &hint(a, 5, "Black b"),
                2,
            )
            .unwrap();
            assert!(
                second
                    .page
                    .mini_template
                    .as_ref()
                    .is_some_and(|t| t.fast_text.is_some()),
                "expected CachedFastText sprite atlas on mini template"
            );
            assert_matches_full(b.clone(), &second.page, r);
            let third = second
                .page
                .try_cached_delta(c.clone(), &hint(b, 7, "Black longer"))
                .unwrap();
            assert_matches_full(c, &third.page, r);
        }
    }

    #[test]
    fn fast_sprite_atlas_matches_styled_text_with_spacing_and_rise() {
        let make = |line: &str| {
            let body = format!(
                "BT /F1 12 Tf 0.2 0.4 0.8 rg 1.5 Tw 0.5 Tc 90 Tz 2 Ts 1 0 0 1 30 310 Tm ({line}) Tj ET\n"
            );
            Arc::new(pdf_test_fixture::document(&[
                "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 450] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".into(),
                format!("<< /Length {:>10} >>\nstream\n{body}endstream", body.len()),
                "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            ]))
        };
        let a = make("Hi a");
        let b = make("Hi ab");
        let c = make("Hi ab cd!");
        let r = req(0);
        let first = update_live_document(
            Arc::new(RetainedPdf::Bytes(a.clone())),
            LiveSnapshot {
                page_index: 0,
                request: r,
                previous: None,
            },
            1,
        )
        .unwrap()
        .unwrap();
        let start = a.windows(4).position(|w| w == b"Hi a").unwrap();
        let hint = |prev_pdf, old_len, replacement: &str| refract_native::tex::PdfDeltaHint {
            prev_pdf,
            content_obj_id: 4,
            str_start: start,
            old_len,
            new_bytes: replacement.as_bytes().to_vec(),
        };
        let second = apply_delta_sync(
            &first.page,
            &first.sizes,
            b.clone(),
            &hint(a, 4, "Hi ab"),
            2,
        )
        .unwrap();
        assert!(
            second
                .page
                .mini_template
                .as_ref()
                .is_some_and(|t| t.fast_text.is_some()),
            "expected CachedFastText for styled text with Tw/Tc/Tz/Ts"
        );
        let assert_close_to_full = |pdf_bytes: Arc<Vec<u8>>, page: &IncrementalPage| {
            let full = render_full_page_for_test(pdf_bytes, r).unwrap();
            let full_bytes = full.image.as_bytes(0).unwrap();
            let stitched = stitch_strips(page);
            assert_eq!(stitched.len(), full_bytes.len());
            let max_diff = stitched
                .iter()
                .zip(full_bytes.iter())
                .map(|(&a, &b)| a.abs_diff(b))
                .max()
                .unwrap_or(0);
            assert!(max_diff <= 1, "styled sprite max channel diff={max_diff}");
        };
        assert_close_to_full(b.clone(), &second.page);
        let third = second
            .page
            .try_cached_delta(c.clone(), &hint(b, 5, "Hi ab cd!"))
            .unwrap();
        assert_close_to_full(c, &third.page);
    }

    #[test]
    fn layered_mini_template_matches_full_render_with_overlapping_image() {
        let img_pixels = b"\x7f\x00\x00\x00\x7f\x00\x00\x00\x7f\x7f\x7f\x00";
        let make_overlap_pdf = |line: &str| {
            // Place a 2x2 image right underneath/touching the edited line's descender.
            let s0 = format!(
                "q 120 0 0 80 20 230 cm /Im1 Do Q\nBT\n/F1 12 Tf\n1 0 0 1 30 310 Tm\n({line}) Tj\nET\n"
            );
            let objects: [String; 7] = [
                "<< /Type /Catalog /Pages 2 0 R >>".into(),
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 450] /Resources << /Font << /F1 5 0 R >> /XObject << /Im1 6 0 R >> >> /Contents 4 0 R >>".into(),
                format!("<< /Length {:>10} >>\nstream\n{s0}endstream", s0.len()),
                "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
                format!(
                    "<< /Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>\nstream\n{}endstream",
                    img_pixels.len(),
                    std::str::from_utf8(img_pixels).unwrap()
                ),
                "<< >>".into(),
            ];
            Arc::new(pdf_test_fixture::document(&objects))
        };
        let pdf_a = make_overlap_pdf("Typing a");
        let pdf_b = make_overlap_pdf("Typing ab");
        let pdf_c = make_overlap_pdf("Typing abcde");
        let r = req(0);
        let first = update_live_document(
            Arc::new(RetainedPdf::Bytes(pdf_a.clone())),
            LiveSnapshot {
                page_index: 0,
                request: r,
                previous: None,
            },
            1,
        )
        .unwrap()
        .unwrap();
        let start_b = pdf_a
            .windows(b"Typing a".len())
            .position(|w| w == b"Typing a")
            .unwrap();
        let hint_b = refract_native::tex::PdfDeltaHint {
            prev_pdf: pdf_a,
            content_obj_id: 4,
            str_start: start_b,
            old_len: b"Typing a".len(),
            new_bytes: b"Typing ab".to_vec(),
        };
        let mut stale = hint_b.clone();
        stale.prev_pdf = Arc::new((*hint_b.prev_pdf).clone());
        assert!(apply_delta_sync(&first.page, &first.sizes, pdf_b.clone(), &stale, 2).is_none());
        let second = apply_delta_sync(&first.page, &first.sizes, pdf_b.clone(), &hint_b, 2)
            .expect("expected layered template creation");
        assert!(
            second
                .page
                .mini_template
                .as_ref()
                .is_some_and(|t| t.bg_band.is_some() && t.fast_text.is_some()),
            "expected cached background band and sprite atlas when image overlaps edited line"
        );
        let assert_close_to_full =
            |pdf_bytes: Arc<Vec<u8>>, page: &IncrementalPage, r: PageRequest| {
                let full = render_full_page_for_test(pdf_bytes, r).unwrap();
                let full_bytes = full.image.as_bytes(0).unwrap();
                let stitched = stitch_strips(page);
                assert_eq!(stitched.len(), full_bytes.len());
                let mut max_diff = 0u8;
                let mut diff_count = 0usize;
                for (i, (&a, &b)) in stitched.iter().zip(full_bytes.iter()).enumerate() {
                    let d = a.abs_diff(b);
                    if d > max_diff {
                        max_diff = d;
                    }
                    if d > 1 && diff_count < 8 {
                        eprintln!("px diff byte={i} got={a} exp={b} diff={d}");
                        diff_count += 1;
                    }
                }
                assert!(
                    max_diff <= 1,
                    "layered mini template max channel diff={max_diff}"
                );
            };
        assert_close_to_full(pdf_b.clone(), &second.page, r);

        // Reuse the cached template with a longer string (tests xref shift!).
        let hint_c = refract_native::tex::PdfDeltaHint {
            prev_pdf: pdf_b,
            content_obj_id: 4,
            str_start: start_b,
            old_len: b"Typing ab".len(),
            new_bytes: b"Typing abcde".to_vec(),
        };
        assert!(second.page.matches_request(r));
        assert!(!second.page.matches_request(PageRequest {
            width: Some(123.),
            ..r
        }));
        let mut wrong_line = hint_c.clone();
        wrong_line.str_start += 1;
        assert!(
            second
                .page
                .try_cached_delta(pdf_c.clone(), &wrong_line)
                .is_none()
        );
        let mut missing_tpl = second.page.clone();
        missing_tpl.mini_template = None;
        assert!(
            missing_tpl
                .try_cached_delta(pdf_c.clone(), &hint_c)
                .is_none()
        );
        let third = second
            .page
            .try_cached_delta(pdf_c.clone(), &hint_c)
            .expect("expected cached layered template hit");
        assert!(Arc::ptr_eq(
            &second.page.mini_template.as_ref().unwrap().suffix,
            &third.page.mini_template.as_ref().unwrap().suffix,
        ));
        assert_close_to_full(pdf_c, &third.page, r);
    }

    #[test]
    fn strip_padding_prevents_atlas_bleed_and_preserves_exact_subtile_crop() {
        // Simulate a 4x2 pure-white strip stretched vertically by 1.22x (the
        // exact ratio where D3D11 linear sampling into a zero-initialized
        // neighbor row blends white (255) over white via non-premultiplied
        // SRC_ALPHA to rgb(234, 234, 234)).
        let unpadded = vec![255u8; 4 * 2 * 4];
        let padded = pad_strip_bgra(&unpadded, 4, 2).expect("pad strip");
        let w_pad = 4 + 2 * STRIP_PAD_PX as usize;
        let sample_over_white = |neighbor_rgba: [f32; 4], d: f32| -> f32 {
            let sr = (1.0 - d) * 255.0 + d * neighbor_rgba[0];
            let sa = (1.0 - d) * 1.0 + d * neighbor_rgba[3];
            sa * sr + (1.0 - sa) * 255.0
        };
        let d = 0.5 - 0.5 / 1.22_f32;
        assert_eq!(
            sample_over_white([0.0, 0.0, 0.0, 0.0], d).round() as u8,
            234
        );
        let top_pad_px = &padded[0..4];
        assert_eq!(
            sample_over_white(
                [
                    top_pad_px[2] as f32,
                    top_pad_px[1] as f32,
                    top_pad_px[0] as f32,
                    top_pad_px[3] as f32 / 255.0,
                ],
                d,
            )
            .round() as u8,
            255
        );

        // Patching inner edge row 0 must update top pad and corner pixels, and
        // patching with identical pixels must return None for cache reuse.
        let mut new_row = vec![255u8; 4 * 4];
        new_row[0..4].copy_from_slice(&[10, 20, 30, 255]);
        let patched = patch_padded_strip(&padded, 4, 2, 0, &new_row, 0, 1).expect("changed");
        let row_bytes = w_pad * 4;
        assert_eq!(&patched[0..4], &[10, 20, 30, 255]);
        assert_eq!(&patched[4..8], &[10, 20, 30, 255]);
        assert_eq!(&patched[row_bytes..row_bytes + 4], &[10, 20, 30, 255]);
        assert!(patch_padded_strip(&patched, 4, 2, 0, &new_row, 0, 1).is_none());

        // Verify adjacent strips share bit-identical edges and that GPUI's
        // paint_image sub_tile crop always selects (1, 1, pixel_width, h_px).
        let img = frame_padded_strip(&unpadded, 4, 2).expect("frame strip");
        let page_bounds = gpui::Bounds::new(
            gpui::point(gpui::px(45.), gpui::px(24.)),
            gpui::size(gpui::px(1425.), gpui::px(1844.)),
        );
        for (pixel_width, pixel_height) in [(400u32, 518u32), (1168, 1517), (1781, 2305)] {
            let ranges = compute_strip_ranges(pixel_height);
            let mut prev_bottom = None;
            for (y_px, height_px) in ranges {
                let strip = PageStrip {
                    y_px,
                    height_px,
                    image: img.clone(),
                };
                let (visible, image_bounds) =
                    strip_paint_bounds(page_bounds, &strip, pixel_width, pixel_height).unwrap();
                if let Some(pb) = prev_bottom {
                    assert_eq!(visible.origin.y, pb, "adjacent strips must touch exactly");
                }
                prev_bottom = Some(visible.origin.y + visible.size.height);
                let x_off = ((visible.origin.x - image_bounds.origin.x) / image_bounds.size.width
                    * (pixel_width + 2 * STRIP_PAD_PX) as f32)
                    .round() as u32;
                let y_off = ((visible.origin.y - image_bounds.origin.y) / image_bounds.size.height
                    * (height_px + 2 * STRIP_PAD_PX) as f32)
                    .round() as u32;
                let sub_w = (visible.size.width / image_bounds.size.width
                    * (pixel_width + 2 * STRIP_PAD_PX) as f32)
                    .round() as u32;
                let sub_h = (visible.size.height / image_bounds.size.height
                    * (height_px + 2 * STRIP_PAD_PX) as f32)
                    .round() as u32;
                assert_eq!((x_off, y_off, sub_w, sub_h), (1, 1, pixel_width, height_px));
            }
        }
    }
}
