use super::{Library, Palette, asset_image};
use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::{Compression, Crc, write::ZlibEncoder};
use gpui::{Context, ObjectFit, RenderImage, Task, Window, div, img, prelude::*, px, rgb};
use image::{ImageFormat, ImageReader, Limits};
use refract_native::{Project, pdf_raster::PageRequest, tex::compiled_pdf_for_thumbnail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Cursor, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_ENTRIES: usize = 60;
const CACHE_BYTES: usize = 2_000_000;
const MAX_PNG_BYTES: u64 = 4_000_000;
const RASTER_LIMIT: u32 = 320;
const INDEX_FILE: &str = "index.json";
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// Metadata of a compiled PDF, captured before it is read for a thumbnail,
/// so an unchanged file can skip the read and hash entirely.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PdfStamp {
    mtime_secs: i64,
    mtime_nanos: u32,
    byte_len: u64,
}

impl PdfStamp {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self::from_modified(metadata.modified().unwrap_or(UNIX_EPOCH), metadata.len())
    }

    fn from_modified(modified: SystemTime, byte_len: u64) -> Self {
        let (mtime_secs, mtime_nanos) = match modified.duration_since(UNIX_EPOCH) {
            Ok(duration) => (duration.as_secs() as i64, duration.subsec_nanos()),
            Err(error) => {
                let duration = error.duration();
                if duration.subsec_nanos() == 0 {
                    (-(duration.as_secs() as i64), 0)
                } else {
                    (
                        -(duration.as_secs() as i64) - 1,
                        1_000_000_000 - duration.subsec_nanos(),
                    )
                }
            }
        };
        Self {
            mtime_secs,
            mtime_nanos,
            byte_len,
        }
    }
}

/// The lightweight index entry persisted in `index.json`: everything needed
/// to validate a cached thumbnail without touching its PNG bytes.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct ThumbnailRecord {
    id: String,
    digest: [u8; 32],
    #[serde(default)]
    mtime_secs: i64,
    #[serde(default)]
    mtime_nanos: u32,
    #[serde(default)]
    byte_len: u64,
    /// BLAKE3 of the PNG bytes in `<id>.png`. Checked on load so an index
    /// record can never be paired with a different scan's PNG file.
    #[serde(default)]
    png_digest: [u8; 32],
}

impl ThumbnailRecord {
    fn stamp(&self) -> PdfStamp {
        PdfStamp {
            mtime_secs: self.mtime_secs,
            mtime_nanos: self.mtime_nanos,
            byte_len: self.byte_len,
        }
    }

    fn matches_stamp(&self, stamp: PdfStamp) -> bool {
        self.stamp() == stamp
    }
}

/// The pre-split cache format: PNG data inlined as base64 in one JSON file.
/// Only read to migrate entries into per-project PNG files. The digest is a
/// legacy SHA-256 and the PDF metadata is unknown, so migrated entries are
/// rehashed (now with BLAKE3) and rescanned before being rewritten.
#[derive(Deserialize, Serialize)]
struct LegacyThumbnailRecord {
    id: String,
    digest: [u8; 32],
    png: String,
}

#[derive(Clone)]
struct Thumbnail {
    record: Arc<ThumbnailRecord>,
    image: Arc<RenderImage>,
    /// Encoded PNG bytes, persisted to `<id>.png` when the record changes.
    png: Arc<[u8]>,
}

impl Thumbnail {
    fn with_stamp(&self, stamp: PdfStamp) -> Self {
        if self.record.matches_stamp(stamp) {
            return self.clone();
        }
        let mut record = (*self.record).clone();
        record.mtime_secs = stamp.mtime_secs;
        record.mtime_nanos = stamp.mtime_nanos;
        record.byte_len = stamp.byte_len;
        Self {
            record: Arc::new(record),
            image: self.image.clone(),
            png: self.png.clone(),
        }
    }
}

#[derive(Default)]
pub(super) struct ProjectThumbnails {
    entries: HashMap<String, Thumbnail>,
    released: Vec<Arc<RenderImage>>,
    loaded: bool,
    /// True while the loaded entries came from the legacy cache and no
    /// split-cache save has succeeded yet. Kept across refreshes (a
    /// cancelled scan must not drop the pending migration) and cleared
    /// only after `save_cache` succeeds.
    migrated_from_legacy: bool,
    scan: Option<Scan>,
}

struct Scan {
    cancel: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl ProjectThumbnails {
    pub(super) fn cancel(&mut self) {
        self.scan = None;
    }

    pub(super) fn release_replaced(&mut self, window: &mut Window) {
        for image in self.released.drain(..) {
            let _ = window.drop_image(image);
        }
    }

    fn set_entries(&mut self, entries: HashMap<String, Thumbnail>) {
        let previous = std::mem::replace(&mut self.entries, entries);
        for (id, thumbnail) in previous {
            if !self
                .entries
                .get(&id)
                .is_some_and(|current| Arc::ptr_eq(&current.image, &thumbnail.image))
            {
                self.released.push(thumbnail.image);
            }
        }
        self.loaded = true;
    }

    pub(super) fn preview(&self, id: &str) -> Option<Arc<RenderImage>> {
        self.entries
            .get(id)
            .map(|thumbnail| thumbnail.image.clone())
    }

    pub(super) fn image(
        &self,
        id: &str,
        grid_mix: f32,
        palette: Palette,
    ) -> Option<impl IntoElement> {
        let thumbnail = self.entries.get(id)?;
        let (width, height) = (38. + 6. * grid_mix, 48. + 12. * grid_mix);
        let dimensions = thumbnail.image.size(0);
        let aspect = dimensions.height.0 as f32 / dimensions.width.0 as f32;
        let content_height = ((width - 2.) * aspect).min(height - 2.);
        Some(
            div()
                .flex_none()
                .w(px(width))
                .h(px(height))
                .rounded(px(3.))
                .border_1()
                .border_color(rgb(palette.border))
                .bg(rgb(0xffffff))
                .overflow_hidden()
                .child(
                    img(thumbnail.image.clone())
                        .w_full()
                        .h(px(content_height))
                        .object_fit(ObjectFit::Contain),
                ),
        )
    }
}

impl Library {
    pub(super) fn refresh_project_thumbnails(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.thumbnails.cancel();
        if self.selection.is_some() {
            return;
        }
        let Some(Ok(projects)) = &self.projects else {
            return;
        };
        let projects = projects.clone();
        let root = self.projects_dir.clone();
        let legacy_path = refract_native::profile_path::Profile::from_projects_dir(&root)
            .project_thumbnails_file();
        let cache_dir = cache_dir_for(&legacy_path);
        let existing = self
            .thumbnails
            .loaded
            .then(|| self.thumbnails.entries.clone());
        let pending_migration = self.thumbnails.migrated_from_legacy;
        let cancel = Arc::new(AtomicBool::new(false));
        let executor = cx.background_executor().clone();
        let guard = cancel.clone();
        let task = cx.spawn_in(window, async move |library, cx| {
            let (existing, migrated_from_legacy) = match existing {
                Some(existing) => (existing, pending_migration),
                None => {
                    let load_dir = cache_dir.clone();
                    let load_legacy = legacy_path.clone();
                    let (cached, migrated) = executor
                        .spawn(async move { load_cache(&load_dir, &load_legacy) })
                        .await;
                    if guard.load(Ordering::Relaxed) {
                        return;
                    }
                    let _ = library.update_in(cx, |library, window, cx| {
                        library.thumbnails.set_entries(cached.clone());
                        library.thumbnails.migrated_from_legacy = migrated;
                        library.thumbnails.release_replaced(window);
                        cx.notify();
                    });
                    (cached, migrated)
                }
            };
            let worker_cancel = guard.clone();
            let (entries, saved) = executor
                .spawn(async move {
                    let entries =
                        load_project_thumbnails(&root, &projects, &existing, &worker_cancel);
                    let saved = !worker_cancel.load(Ordering::Relaxed)
                        && should_save_cache(migrated_from_legacy, &existing, &entries)
                        && save_cache(
                            &cache_dir,
                            &legacy_path,
                            &projects,
                            migrated_from_legacy,
                            &existing,
                            &entries,
                        )
                        .is_ok();
                    (entries, saved)
                })
                .await;
            if !guard.load(Ordering::Relaxed) {
                let _ = library.update_in(cx, |library, window, cx| {
                    library.thumbnails.set_entries(entries);
                    if saved {
                        library.thumbnails.migrated_from_legacy = false;
                    }
                    library.thumbnails.release_replaced(window);
                    library.thumbnails.scan = None;
                    cx.notify();
                });
            }
        });
        self.thumbnails.scan = Some(Scan {
            cancel,
            _task: task,
        });
    }
}

fn load_project_thumbnails(
    root: &Path,
    projects: &[Project],
    existing: &HashMap<String, Thumbnail>,
    cancelled: &AtomicBool,
) -> HashMap<String, Thumbnail> {
    let mut entries = HashMap::new();
    for project in projects {
        if entries.len() == MAX_ENTRIES || cancelled.load(Ordering::Relaxed) {
            break;
        }
        let cached = existing.get(&project.id);
        if let Some(thumbnail) =
            load_thumbnail(root, project, cached).unwrap_or_else(|_| cached.cloned())
        {
            entries.insert(project.id.clone(), thumbnail);
        }
    }
    entries
}

fn compiled_pdf_path(root: &Path, project: &Project) -> Option<PathBuf> {
    // Mirror the project-id rules `compiled_pdf_for_thumbnail` enforces so
    // the metadata fast path can never stat a path outside the projects
    // directory for a crafted id. The authoritative read still goes through
    // `compiled_pdf_for_thumbnail` and its build-directory checks.
    if !is_valid_project_id(&project.id) {
        return None;
    }
    Some(
        root.join(&project.id)
            .join(".refract-build")
            .join("main.pdf"),
    )
}

fn is_valid_project_id(id: &str) -> bool {
    id.len() == 36
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

fn pdf_stamp(root: &Path, project: &Project) -> Option<PdfStamp> {
    let path = compiled_pdf_path(root, project)?;
    let build_dir = path.parent()?;
    let file_info = fs::symlink_metadata(&path).ok()?;
    if !file_info.is_file() || file_info.file_type().is_symlink() {
        return None;
    }
    let dir_info = fs::symlink_metadata(build_dir).ok()?;
    if !dir_info.is_dir() || dir_info.file_type().is_symlink() {
        return None;
    }
    // `file_info` is the symlink metadata of a confirmed regular file (the
    // symlink cases returned above), so its mtime and length are the file's
    // own. Reuse it instead of a second stat that would follow links.
    Some(PdfStamp::from_metadata(&file_info))
}

fn load_thumbnail(
    root: &Path,
    project: &Project,
    existing: Option<&Thumbnail>,
) -> io::Result<Option<Thumbnail>> {
    // Capture the stamp before reading the PDF. If the file is replaced
    // while it is being read the stamp lags the content, so the next lookup
    // rehashes instead of trusting a stamp taken after the read. A match
    // against the cached record skips the read and the hash entirely.
    let stamp = pdf_stamp(root, project);
    if let Some(existing) = existing
        && stamp.is_some_and(|stamp| existing.record.matches_stamp(stamp))
    {
        return Ok(Some(existing.clone()));
    }
    let Some(pdf) = compiled_pdf_for_thumbnail(root, project)? else {
        return Ok(None);
    };
    let digest = *blake3::hash(&pdf).as_bytes();
    let stamp = stamp.unwrap_or(PdfStamp {
        mtime_secs: 0,
        mtime_nanos: 0,
        byte_len: pdf.len() as u64,
    });
    if let Some(existing) = existing.filter(|entry| entry.record.digest == digest) {
        return Ok(Some(existing.with_stamp(stamp)));
    }
    let (image, png) = rasterize_thumbnail(
        Arc::new(pdf),
        PageRequest {
            index: 0,
            width: Some(180.),
            height: Some(256.),
            pixel_budget: 80_000,
            display_scale: 1.,
        },
    )?;
    let png_digest = *blake3::hash(&png).as_bytes();
    Ok(Some(Thumbnail {
        record: Arc::new(ThumbnailRecord {
            id: project.id.clone(),
            digest,
            mtime_secs: stamp.mtime_secs,
            mtime_nanos: stamp.mtime_nanos,
            byte_len: stamp.byte_len,
            png_digest,
        }),
        image,
        png: Arc::from(png),
    }))
}

#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    feature = "portable-pdf"
))]
fn rasterize_thumbnail(
    pdf: Arc<Vec<u8>>,
    request: PageRequest,
) -> io::Result<(Arc<RenderImage>, Vec<u8>)> {
    let page = refract_native::pdf_raster::portable::render_retained(
        &refract_native::tex::RetainedPdf::Bytes(pdf),
        request,
    )?;
    let (width, height) = (page.layout.pixel_width, page.layout.pixel_height);
    // Encode before `frame_image` swaps RGBA into GPUI's BGRA order, so the
    // PNG comes straight from the rasterizer's slice: no clone, and no
    // second channel swap to convert the bytes back.
    let png = encode_thumbnail_png(&page.rgba, width, height, false)?;
    let buffer = image::RgbaImage::from_raw(width, height, page.rgba).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "The PDF page bitmap is incomplete.",
        )
    })?;
    Ok((asset_image::frame_image(buffer), png))
}

#[cfg(not(all(
    any(target_os = "linux", target_os = "macos"),
    feature = "portable-pdf"
)))]
fn rasterize_thumbnail(
    pdf: Arc<Vec<u8>>,
    request: PageRequest,
) -> io::Result<(Arc<RenderImage>, Vec<u8>)> {
    let page = super::pdf_view::raster_pdf_bytes(pdf, request)?;
    let image = page.image;
    let size = image.size(0);
    let (width, height): (u32, u32) = (size.width.into(), size.height.into());
    let bgra = image
        .as_bytes(0)
        .ok_or_else(|| io::Error::other("Empty PDF thumbnail"))?;
    // The rasterizer hands GPUI BGRA bytes. Fold the red/blue swap into the
    // PNG encoding instead of cloning the buffer to swap it back.
    let png = encode_thumbnail_png(bgra, width, height, true)?;
    Ok((image, png))
}

/// Encode an 8-bit RGBA PNG from a borrowed pixel slice. When
/// `swap_red_blue` is set the slice is BGRA and each pixel is swapped as it
/// is written, avoiding an owned copy of the whole frame.
fn encode_thumbnail_png(
    bytes: &[u8],
    width: u32,
    height: u32,
    swap_red_blue: bool,
) -> io::Result<Vec<u8>> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "Invalid thumbnail buffer");
    if width == 0 || height == 0 {
        return Err(invalid());
    }
    let row_len = usize::try_from(width)
        .ok()
        .and_then(|width| width.checked_mul(4))
        .ok_or_else(invalid)?;
    let expected = row_len
        .checked_mul(usize::try_from(height).map_err(|_| invalid())?)
        .ok_or_else(invalid)?;
    if bytes.len() != expected {
        return Err(invalid());
    }
    let mut png = Vec::with_capacity(expected / 2 + 64);
    png.extend_from_slice(PNG_SIGNATURE);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    let mut compressor = ZlibEncoder::new(Vec::new(), Compression::fast());
    let mut row = Vec::with_capacity(row_len + 1);
    for scanline in bytes.chunks_exact(row_len) {
        row.clear();
        row.push(0);
        if swap_red_blue {
            for pixel in scanline.as_chunks::<4>().0 {
                row.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
            }
        } else {
            row.extend_from_slice(scanline);
        }
        compressor.write_all(&row)?;
    }
    let compressed = compressor.finish()?;
    write_png_chunk(&mut png, b"IDAT", &compressed);
    write_png_chunk(&mut png, b"IEND", &[]);
    Ok(png)
}

fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = Crc::new();
    crc.update(kind);
    crc.update(data);
    out.extend_from_slice(&crc.sum().to_be_bytes());
}

fn cache_dir_for(legacy_path: &Path) -> PathBuf {
    let parent = legacy_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let stem = legacy_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("thumbnails");
    parent.join(stem)
}

fn index_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(INDEX_FILE)
}

fn png_path(cache_dir: &Path, id: &str) -> Option<PathBuf> {
    valid_cache_id(id).then(|| cache_dir.join(format!("{id}.png")))
}

fn valid_cache_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Load the split cache: the metadata index plus one PNG per project. When
/// no usable index exists, fall back to migrating the legacy monolithic
/// cache file in memory; the next save rewrites it in split form. The
/// returned flag marks that fallback so the caller saves the split cache
/// even when the scan leaves every migrated record unchanged (or the
/// legacy cache was empty).
fn load_cache(cache_dir: &Path, legacy_path: &Path) -> (HashMap<String, Thumbnail>, bool) {
    match load_split_cache(cache_dir) {
        Some(entries) => (entries, false),
        None => (load_legacy_cache(legacy_path), legacy_path.exists()),
    }
}

fn should_save_cache(
    migrated_from_legacy: bool,
    previous: &HashMap<String, Thumbnail>,
    current: &HashMap<String, Thumbnail>,
) -> bool {
    migrated_from_legacy || cache_changed(previous, current)
}

fn load_split_cache(cache_dir: &Path) -> Option<HashMap<String, Thumbnail>> {
    let records: Vec<ThumbnailRecord> = File::open(index_path(cache_dir))
        .ok()
        .and_then(|file| serde_json::from_reader(file.take(CACHE_BYTES as u64)).ok())?;
    Some(
        records
            .into_iter()
            .take(MAX_ENTRIES)
            .filter_map(|record| {
                let path = png_path(cache_dir, &record.id)?;
                let file = File::open(path).ok()?;
                if file.metadata().ok()?.len() > MAX_PNG_BYTES {
                    return None;
                }
                let mut png = Vec::new();
                file.take(MAX_PNG_BYTES).read_to_end(&mut png).ok()?;
                thumbnail_from_png(record, png)
            })
            .collect(),
    )
}

fn load_legacy_cache(path: &Path) -> HashMap<String, Thumbnail> {
    let records: Vec<LegacyThumbnailRecord> = File::open(path)
        .ok()
        .and_then(|file| serde_json::from_reader(file.take(CACHE_BYTES as u64)).ok())
        .unwrap_or_default();
    records
        .into_iter()
        .take(MAX_ENTRIES)
        .filter_map(|record| {
            if !valid_cache_id(&record.id) {
                return None;
            }
            let png = STANDARD.decode(&record.png).ok()?;
            let png_digest = *blake3::hash(&png).as_bytes();
            thumbnail_from_png(
                ThumbnailRecord {
                    id: record.id,
                    digest: record.digest,
                    mtime_secs: 0,
                    mtime_nanos: 0,
                    byte_len: 0,
                    png_digest,
                },
                png,
            )
        })
        .collect()
}

fn thumbnail_from_png(record: ThumbnailRecord, png: Vec<u8>) -> Option<(String, Thumbnail)> {
    if record.png_digest != *blake3::hash(&png).as_bytes() {
        return None;
    }
    let mut reader = ImageReader::with_format(Cursor::new(png.as_slice()), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(RASTER_LIMIT);
    limits.max_image_height = Some(RASTER_LIMIT);
    limits.max_alloc = Some(u64::from(RASTER_LIMIT) * u64::from(RASTER_LIMIT) * 4);
    reader.limits(limits);
    let image = asset_image::frame_image(reader.decode().ok()?.into_rgba8());
    Some((
        record.id.clone(),
        Thumbnail {
            record: Arc::new(record),
            image,
            png: Arc::from(png),
        },
    ))
}

fn cache_changed(
    previous: &HashMap<String, Thumbnail>,
    current: &HashMap<String, Thumbnail>,
) -> bool {
    previous.len() != current.len()
        || current.iter().any(|(id, value)| {
            previous
                .get(id)
                .is_none_or(|previous| previous.record != value.record)
        })
}

/// Persist the split cache. Index records are tiny, so the index is rewritten
/// whenever anything changed; a project's PNG file is only rewritten when its
/// PNG bytes changed (or the file is missing), so updating one thumbnail does
/// not rewrite the other projects' PNGs, and a metadata-only record change
/// (same PNG) rewrites the index without touching the PNG file. While a
/// legacy migration is pending (`rewrite_pngs`) every PNG is rewritten: a
/// previous save may have failed after its entries were already published as
/// the in-memory baseline, and byte equality with that baseline must not
/// skip a PNG whose write never reached disk. Per-PNG writes flush and
/// persist without `sync_all` (the index keeps it as the commit point); a
/// crash that loses a PNG is caught by the index `png_digest` check on load.
fn save_cache(
    cache_dir: &Path,
    legacy_path: &Path,
    projects: &[Project],
    rewrite_pngs: bool,
    previous: &HashMap<String, Thumbnail>,
    entries: &HashMap<String, Thumbnail>,
) -> io::Result<()> {
    fs::create_dir_all(cache_dir)?;
    let ordered: Vec<&Thumbnail> = projects
        .iter()
        .filter_map(|project| entries.get(&project.id))
        .filter(|thumbnail| png_path(cache_dir, &thumbnail.record.id).is_some())
        .take(MAX_ENTRIES)
        .collect();
    for thumbnail in &ordered {
        let Some(path) = png_path(cache_dir, &thumbnail.record.id) else {
            continue;
        };
        let changed = previous
            .get(&thumbnail.record.id)
            .is_none_or(|previous| previous.png != thumbnail.png);
        if rewrite_pngs || changed || !path.exists() {
            write_file_atomically(&path, &thumbnail.png, false)?;
        }
    }
    let records: Vec<ThumbnailRecord> = ordered
        .iter()
        .map(|thumbnail| (*thumbnail.record).clone())
        .collect();
    let index = index_path(cache_dir);
    write_file_atomically(&index, &serde_json::to_vec(&records)?, true)?;
    // Drop PNGs for projects that no longer have a thumbnail.
    let current: HashSet<&str> = ordered
        .iter()
        .map(|thumbnail| thumbnail.record.id.as_str())
        .collect();
    if let Ok(read_dir) = fs::read_dir(cache_dir) {
        for entry in read_dir.flatten() {
            let path = entry.path();
            if !path.extension().is_some_and(|ext| ext == "png") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if valid_cache_id(stem) && !current.contains(stem) {
                let _ = fs::remove_file(path);
            }
        }
    }
    // The split cache supersedes the monolithic legacy file.
    if legacy_path != index.as_path() {
        match fs::remove_file(legacy_path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn write_file_atomically(path: &Path, bytes: &[u8], sync_all: bool) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut stage = tempfile::NamedTempFile::new_in(parent)?;
    stage.write_all(bytes)?;
    stage.flush()?;
    if sync_all {
        stage.as_file().sync_all()?;
    }
    stage.persist(path).map(|_| ()).map_err(|error| error.error)
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::initialize_app;
    use gpui::{TestAppContext, size, test::TestWindowExt as _};
    use gpui_component::Root;
    use refract_native::create_project;

    #[gpui::test]
    fn grid_thumbnail_stays_at_the_top_when_a_project_title_wraps(cx: &mut TestAppContext) {
        // (The shared worker lock is taken in assert_grid_icon_alignment.)
        assert_grid_icon_alignment(cx, true);
    }

    #[gpui::test]
    fn grid_placeholder_stays_at_the_top_when_a_project_title_wraps(cx: &mut TestAppContext) {
        assert_grid_icon_alignment(cx, false);
    }

    fn assert_grid_icon_alignment(cx: &mut TestAppContext, with_preview: bool) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let short = create_project(&projects, "Short title").unwrap();
        let long = create_project(
            &projects,
            "A long project title that wraps across several lines in the project grid",
        )
        .unwrap();
        if with_preview {
            let pdf = STANDARD
                .decode(
                    include_str!("../../test/fixtures/parity-document.pdf.b64")
                        .lines()
                        .collect::<String>(),
                )
                .unwrap();
            for project in [&short, &long] {
                let build = projects.join(&project.id).join(".refract-build");
                fs::create_dir(&build).unwrap();
                fs::write(build.join("main.pdf"), &pdf).unwrap();
            }
        }
        let entries = load_project_thumbnails(
            &projects,
            &[short.clone(), long.clone()],
            &HashMap::new(),
            &AtomicBool::new(false),
        );
        assert_eq!(entries.len(), if with_preview { 2 } else { 0 });

        cx.update(initialize_app);
        let (_, cx) = cx.add_window_view(|window, cx| {
            let library = cx.new(|cx| {
                let mut library = Library::new(projects, window, cx);
                library.set_library_grid(true, cx);
                library.thumbnails.cancel();
                library.thumbnails.set_entries(entries);
                library
            });
            Root::new(library, window, cx)
        });
        cx.simulate_resize(size(px(1100.), px(800.)));
        cx.refresh().unwrap();
        cx.update(|window, _| {
            let [short_icon, long_icon] = [&short, &long]
                .map(|project| window.find(format!("project-icon/{}", project.id)).bounds());
            let short_title = window.find(format!("project-title/{}", short.id)).bounds();
            let long_title = window.find(format!("project-title/{}", long.id)).bounds();
            assert!(long_title.size.height > short_title.size.height);
            let expected_size = if with_preview {
                size(px(44.), px(60.))
            } else {
                size(px(40.), px(50.))
            };
            assert_eq!(short_icon.size, expected_size);
            assert_eq!(short_icon.size, long_icon.size);
            assert_eq!(short_icon.top(), long_icon.top());
        });
    }

    fn fixture_pdf() -> Vec<u8> {
        STANDARD
            .decode(
                include_str!("../../test/fixtures/parity-document.pdf.b64")
                    .lines()
                    .collect::<String>(),
            )
            .unwrap()
    }

    fn project_pdf_path(projects: &Path, project: &Project) -> PathBuf {
        projects
            .join(&project.id)
            .join(".refract-build")
            .join("main.pdf")
    }

    fn write_project_pdf(projects: &Path, project: &Project, bytes: &[u8]) {
        let path = project_pdf_path(projects, project);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn set_modified_time(path: &Path, modified: SystemTime) {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
    }

    /// Same-length mutation of the fixture header: still a PDF, but a
    /// different digest and (once written) a different mtime.
    fn mutated_fixture_pdf(pdf: &[u8]) -> Vec<u8> {
        assert!(pdf.starts_with(b"%PDF-"));
        let mut mutated = pdf.to_vec();
        mutated[7] = if mutated[7] == b'4' { b'7' } else { b'4' };
        mutated
    }

    fn generate_thumbnail(projects: &Path, project: &Project) -> Thumbnail {
        let entries = load_project_thumbnails(
            projects,
            std::slice::from_ref(project),
            &HashMap::new(),
            &AtomicBool::new(false),
        );
        entries.get(&project.id).unwrap().clone()
    }

    #[test]
    fn thumbnail_png_encoding_swaps_red_and_blue_when_asked() {
        // BGRA input for a red and a blue pixel encodes to RGBA PNG bytes.
        let bgra = [0, 0, 255, 255, 255, 0, 0, 255];
        let png = encode_thumbnail_png(&bgra, 2, 1, true).unwrap();
        let decoded = ImageReader::with_format(Cursor::new(png), ImageFormat::Png)
            .decode()
            .unwrap()
            .into_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(decoded.get_pixel(1, 0).0, [0, 0, 255, 255]);

        // RGBA input is written unchanged.
        let rgba = [255, 0, 0, 255, 0, 0, 255, 255];
        let png = encode_thumbnail_png(&rgba, 2, 1, false).unwrap();
        let decoded = ImageReader::with_format(Cursor::new(png), ImageFormat::Png)
            .decode()
            .unwrap()
            .into_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(decoded.get_pixel(1, 0).0, [0, 0, 255, 255]);
    }

    #[test]
    fn matching_pdf_metadata_short_circuits_before_reading_the_pdf() {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Fast path").unwrap();
        let pdf = fixture_pdf();
        write_project_pdf(&projects, &project, &pdf);
        let thumbnail = generate_thumbnail(&projects, &project);
        let path = project_pdf_path(&projects, &project);
        let stamp = pdf_stamp(&projects, &project).unwrap();
        assert_eq!(thumbnail.record.stamp(), stamp);
        assert_eq!(stamp.byte_len, pdf.len() as u64);
        assert_eq!(thumbnail.record.digest, *blake3::hash(&pdf).as_bytes());

        // Replace the PDF content while preserving its stamp exactly: same
        // length, restored mtime. Reading or hashing it now would produce a
        // different thumbnail (or fail), so only the metadata fast path can
        // return the cached entry untouched.
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, mutated_fixture_pdf(&pdf)).unwrap();
        set_modified_time(&path, modified);
        assert_eq!(pdf_stamp(&projects, &project), Some(stamp));

        let loaded = load_thumbnail(&projects, &project, Some(&thumbnail))
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&loaded.image, &thumbnail.image));
        assert!(Arc::ptr_eq(&loaded.record, &thumbnail.record));
    }

    #[cfg(unix)]
    #[test]
    fn pdf_stamp_rejects_a_symlinked_compiled_pdf() {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Symlink").unwrap();
        let real = profile.path().join("real.pdf");
        fs::write(&real, b"%PDF-1.4\n").unwrap();
        let path = project_pdf_path(&projects, &project);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        assert_eq!(pdf_stamp(&projects, &project), None);
    }

    #[test]
    fn changed_pdf_invalidates_the_cached_thumbnail() {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        use std::time::Duration;

        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Invalidation").unwrap();
        let pdf = fixture_pdf();
        write_project_pdf(&projects, &project, &pdf);
        let thumbnail = generate_thumbnail(&projects, &project);
        let path = project_pdf_path(&projects, &project);
        let original_modified = fs::metadata(&path).unwrap().modified().unwrap();

        let changed = mutated_fixture_pdf(&pdf);
        write_project_pdf(&projects, &project, &changed);
        // Distinct mtime explicitly, not whatever the filesystem tick gives.
        set_modified_time(&path, original_modified + Duration::from_secs(61));
        let loaded = load_thumbnail(&projects, &project, Some(&thumbnail))
            .unwrap()
            .unwrap();
        assert!(!Arc::ptr_eq(&loaded.image, &thumbnail.image));
        assert_eq!(loaded.record.digest, *blake3::hash(&changed).as_bytes());
        assert_ne!(loaded.record.digest, thumbnail.record.digest);
        assert_eq!(
            loaded.record.stamp(),
            pdf_stamp(&projects, &project).unwrap()
        );
        assert_eq!(loaded.record.byte_len, changed.len() as u64);
    }

    #[test]
    fn legacy_cache_migrates_to_index_and_per_project_pngs() {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        use std::time::Duration;

        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let keep = create_project(&projects, "Keep").unwrap();
        let change = create_project(&projects, "Change").unwrap();
        let pdf = fixture_pdf();
        for project in [&keep, &change] {
            write_project_pdf(&projects, project, &pdf);
        }
        let generated = load_project_thumbnails(
            &projects,
            &[keep.clone(), change.clone()],
            &HashMap::new(),
            &AtomicBool::new(false),
        );
        assert_eq!(generated.len(), 2);
        let keep_thumbnail = generated.get(&keep.id).unwrap().clone();

        // A legacy monolithic cache holding only `keep`, with a placeholder
        // digest and no PDF metadata.
        let legacy_path = profile.path().join(".refract-native-thumbnails.json");
        let cache_dir = cache_dir_for(&legacy_path);
        let legacy = vec![LegacyThumbnailRecord {
            id: keep.id.clone(),
            digest: [7u8; 32],
            png: STANDARD.encode(&keep_thumbnail.png),
        }];
        fs::write(&legacy_path, serde_json::to_vec(&legacy).unwrap()).unwrap();

        let (migrated, from_legacy) = load_cache(&cache_dir, &legacy_path);
        assert!(from_legacy);
        // The legacy flag alone forces a save, even if the scan retained
        // every migrated entry unchanged.
        assert!(should_save_cache(from_legacy, &migrated, &migrated));
        assert!(!should_save_cache(false, &migrated, &migrated));
        let migrated_keep = migrated.get(&keep.id).expect("legacy entry migrated");
        assert_eq!(migrated_keep.record.digest, [7u8; 32]);
        assert_eq!(migrated_keep.record.mtime_secs, 0);
        assert_eq!(migrated_keep.record.byte_len, 0);
        assert_eq!(
            migrated_keep.record.png_digest,
            *blake3::hash(&keep_thumbnail.png).as_bytes()
        );
        assert!(!cache_dir.exists());

        // Saving writes the split cache and removes the legacy file. While
        // migration is pending every PNG is rewritten.
        save_cache(
            &cache_dir,
            &legacy_path,
            &[keep.clone(), change.clone()],
            from_legacy,
            &migrated,
            &generated,
        )
        .unwrap();
        assert!(!legacy_path.exists());
        let keep_png = cache_dir.join(format!("{}.png", keep.id));
        assert_eq!(
            fs::read(&keep_png).unwrap().as_slice(),
            &keep_thumbnail.png[..]
        );
        let index_text = fs::read_to_string(index_path(&cache_dir)).unwrap();
        assert!(!index_text.contains("\"png\""));
        let records: Vec<ThumbnailRecord> = serde_json::from_str(&index_text).unwrap();
        assert_eq!(records.len(), 2);
        let keep_record = records.iter().find(|record| record.id == keep.id).unwrap();
        assert_eq!(keep_record.digest, keep_thumbnail.record.digest);
        assert_eq!(keep_record.stamp(), pdf_stamp(&projects, &keep).unwrap());

        let (reloaded, from_legacy) = load_cache(&cache_dir, &legacy_path);
        assert!(!from_legacy);
        assert_eq!(reloaded.len(), 2);
        assert_eq!(
            reloaded.get(&keep.id).unwrap().record.as_ref(),
            keep_thumbnail.record.as_ref()
        );

        // Updating one thumbnail must not rewrite the other's PNG file.
        let sentinel = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        for id in [&keep.id, &change.id] {
            set_modified_time(&cache_dir.join(format!("{id}.png")), sentinel);
        }
        // A metadata-only record change (same PNG bytes, e.g. the PDF was
        // touched) rewrites the index but must not rewrite the PNG file.
        let mut metadata_only = reloaded.clone();
        let keep_thumb = metadata_only.get(&keep.id).unwrap().clone();
        let mut keep_record = (*keep_thumb.record).clone();
        keep_record.mtime_secs += 1;
        metadata_only.insert(
            keep.id.clone(),
            Thumbnail {
                record: Arc::new(keep_record),
                image: keep_thumb.image.clone(),
                png: keep_thumb.png.clone(),
            },
        );
        save_cache(
            &cache_dir,
            &legacy_path,
            &[keep.clone(), change.clone()],
            false,
            &reloaded,
            &metadata_only,
        )
        .unwrap();
        assert_eq!(
            fs::metadata(&keep_png).unwrap().modified().unwrap(),
            sentinel
        );
        let (reloaded, _) = load_cache(&cache_dir, &legacy_path);
        assert_eq!(
            reloaded.get(&keep.id).unwrap().record.mtime_secs,
            keep_thumbnail.record.mtime_secs + 1
        );
        let replacement_png = encode_thumbnail_png(&[0, 0, 255, 255], 1, 1, false).unwrap();
        let mut updated = reloaded.clone();
        let changed_thumbnail = updated.get(&change.id).unwrap().clone();
        let mut changed_record = (*changed_thumbnail.record).clone();
        changed_record.digest = [9u8; 32];
        changed_record.png_digest = *blake3::hash(&replacement_png).as_bytes();
        updated.insert(
            change.id.clone(),
            Thumbnail {
                record: Arc::new(changed_record),
                image: changed_thumbnail.image.clone(),
                png: Arc::from(replacement_png.clone()),
            },
        );
        save_cache(
            &cache_dir,
            &legacy_path,
            &[keep.clone(), change.clone()],
            false,
            &reloaded,
            &updated,
        )
        .unwrap();
        assert_eq!(
            fs::metadata(&keep_png).unwrap().modified().unwrap(),
            sentinel
        );
        let change_png = cache_dir.join(format!("{}.png", change.id));
        assert_ne!(
            fs::metadata(&change_png).unwrap().modified().unwrap(),
            sentinel
        );
        assert_eq!(
            fs::read(&change_png).unwrap().as_slice(),
            &replacement_png[..]
        );
        let (reloaded, from_legacy) = load_cache(&cache_dir, &legacy_path);
        assert!(!from_legacy);
        assert_eq!(reloaded.get(&change.id).unwrap().record.digest, [9u8; 32]);
    }

    #[test]
    fn empty_legacy_cache_migrates_even_without_thumbnail_changes() {
        let profile = tempfile::tempdir().unwrap();
        let legacy_path = profile.path().join(".refract-native-thumbnails.json");
        let cache_dir = cache_dir_for(&legacy_path);
        fs::write(&legacy_path, b"[]").unwrap();

        let (entries, migrated) = load_cache(&cache_dir, &legacy_path);
        assert!(entries.is_empty());
        assert!(migrated);
        // A cancelled first scan skips the save; the pending-migration flag
        // carried into the next refresh still forces it, even though an
        // empty scan has no record changes.
        assert!(should_save_cache(migrated, &entries, &entries));
        save_cache(&cache_dir, &legacy_path, &[], migrated, &entries, &entries).unwrap();
        assert!(!legacy_path.exists());
        assert!(index_path(&cache_dir).exists());

        let (entries, migrated) = load_cache(&cache_dir, &legacy_path);
        assert!(entries.is_empty());
        assert!(!migrated);
    }

    #[test]
    fn failed_png_write_is_retried_while_migration_is_pending() {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Retry").unwrap();
        let legacy_path = profile.path().join(".refract-native-thumbnails.json");
        let cache_dir = cache_dir_for(&legacy_path);
        let png_bytes = encode_thumbnail_png(&[255, 0, 0, 255], 1, 1, false).unwrap();
        let thumbnail = Thumbnail {
            record: Arc::new(ThumbnailRecord {
                id: project.id.clone(),
                digest: [3u8; 32],
                mtime_secs: 1,
                mtime_nanos: 0,
                byte_len: 123,
                png_digest: *blake3::hash(&png_bytes).as_bytes(),
            }),
            image: asset_image::frame_image(image::RgbaImage::new(1, 1)),
            png: Arc::from(png_bytes.clone()),
        };
        let entries: HashMap<String, Thumbnail> =
            [(project.id.clone(), thumbnail)].into_iter().collect();

        // Block the PNG path with a directory so the first save fails after
        // the scanned entries were already published in memory.
        let png_file = cache_dir.join(format!("{}.png", project.id));
        fs::create_dir_all(&png_file).unwrap();
        assert!(
            save_cache(
                &cache_dir,
                &legacy_path,
                std::slice::from_ref(&project),
                true,
                &HashMap::new(),
                &entries,
            )
            .is_err()
        );

        // Retry with the published entries as the baseline, as the next
        // refresh would: byte equality alone would skip the PNG, but the
        // pending-migration rewrite must overwrite the stale file left at
        // the path and write a matching index.
        fs::remove_dir(&png_file).unwrap();
        let stale_png = encode_thumbnail_png(&[0, 255, 0, 255], 1, 1, false).unwrap();
        fs::write(&png_file, &stale_png).unwrap();
        save_cache(
            &cache_dir,
            &legacy_path,
            std::slice::from_ref(&project),
            true,
            &entries,
            &entries,
        )
        .unwrap();
        assert_eq!(fs::read(&png_file).unwrap(), png_bytes);
        let (reloaded, migrated) = load_cache(&cache_dir, &legacy_path);
        assert!(!migrated);
        assert_eq!(reloaded.len(), 1);
        assert_eq!(
            reloaded.get(&project.id).unwrap().record.as_ref(),
            entries.get(&project.id).unwrap().record.as_ref()
        );
    }
}
