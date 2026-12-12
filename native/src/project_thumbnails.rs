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
        Arc, Mutex,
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
/// Upper bound on simultaneous PDF rasterizations for library cards.
const MAX_THUMBNAIL_WORKERS: usize = 4;
/// Bounded result channel between the workers and the UI drain task, so a
/// fast scan cannot queue unbounded thumbnails ahead of the UI.
const THUMBNAIL_CHANNEL_CAPACITY: usize = 8;
/// Results merged (and notified) per batch on the UI task while a scan
/// streams in, so cards populate progressively.
const THUMBNAIL_BATCH_SIZE: usize = 4;
/// Maximum number of queued, running and out-of-order results combined.
const QUEUE_LOOKAHEAD: usize = 16;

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
    /// Records as last loaded from or saved to the split cache: the
    /// baseline `should_save_cache` and `save_cache` compare against.
    /// Advanced only by the initial cache load or a successful save —
    /// never by streamed merges — so a cancelled scan's partial entries
    /// cannot make the next scan skip persisting them, or write an
    /// index whose records point at stale PNG files. Records only: the
    /// baseline must not retain strong `RenderImage`/PNG-byte references
    /// to thumbnails the live entries have already replaced. Shared
    /// behind a mutex so the background save commits it in the same
    /// operation that writes the cache, independently of the UI task
    /// (which cancellation may drop mid-save).
    persisted: Arc<Mutex<HashMap<String, Arc<ThumbnailRecord>>>>,
    /// Serializes cache saves across refreshes so a slower save cannot
    /// overwrite a newer scan's index after it.
    save_lock: Arc<Mutex<()>>,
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

    /// Merge one streamed batch into the live entries, releasing the GPU
    /// image of any entry it replaces. Entries the scan has not reached
    /// yet keep showing their previous thumbnails; `finish_scan`
    /// reconciles the map with the completed scan.
    fn merge_entries(&mut self, batch: Vec<(String, Thumbnail)>) {
        for (id, thumbnail) in batch {
            let replaced = self.entries.insert(id.clone(), thumbnail);
            if let Some(previous) = replaced
                && !Arc::ptr_eq(&previous.image, &self.entries[&id].image)
            {
                self.released.push(previous.image);
            }
        }
        self.loaded = true;
    }

    /// Publish a completed scan: replace the live entries with exactly the
    /// scanned thumbnails and, only when the cache was saved, clear the
    /// pending legacy migration and advance the persisted baseline to
    /// what is now on disk. A cancelled scan never reaches here (its
    /// partial merges stay live but unpersisted), so both the migration
    /// flag and the baseline survive cancellation untouched and the next
    /// refresh still saves the split cache.
    fn finish_scan(&mut self, entries: HashMap<String, Thumbnail>, saved: bool) {
        self.set_entries(entries);
        if saved {
            self.migrated_from_legacy = false;
            // The save task already committed this baseline when it
            // wrote the cache; assigning again is idempotent and keeps
            // direct finish_scan callers (tests) honest.
            *self
                .persisted
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                persisted_records(&self.entries);
        }
    }

    fn is_current_scan(&self, cancel: &Arc<AtomicBool>) -> bool {
        self.scan
            .as_ref()
            .is_some_and(|scan| Arc::ptr_eq(&scan.cancel, cancel))
    }

    pub(super) fn preview(&self, id: &str) -> Option<Arc<RenderImage>> {
        self.entries
            .get(id)
            .map(|thumbnail| thumbnail.image.clone())
    }

    #[cfg(all(test, feature = "ui-tests"))]
    pub(super) fn insert_for_test(&mut self, id: &str, image: Arc<RenderImage>) {
        self.entries.insert(
            id.to_owned(),
            Thumbnail {
                record: Arc::new(ThumbnailRecord {
                    id: id.to_owned(),
                    digest: [0; 32],
                    mtime_secs: 0,
                    mtime_nanos: 0,
                    byte_len: 0,
                    png_digest: [0; 32],
                }),
                image,
                png: Arc::from([]),
            },
        );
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
        // Scan what is on screen first: the queue follows the home
        // screen's rendered order (expanded folder sections, then root
        // cards), then the remaining visible projects, then the rest of
        // the library. The drain caps produced thumbnails at
        // MAX_ENTRIES; the queue itself is not truncated.
        let query = self.project_query.read(cx).value().to_lowercase();
        let visible_indices = self.catalog.visible_project_indices(&projects, &query);
        let visible: Vec<&Project> = visible_indices
            .iter()
            .map(|&index| &projects[index])
            .collect();
        let rendered = self.catalog.folders.rendered_order(
            &visible,
            &self.catalog.expanded_folders,
            !query.is_empty(),
        );
        let queue_projects = scan_queue(&projects, &visible, &rendered);
        let root = self.projects_dir.clone();
        let legacy_path = refract_native::profile_path::Profile::from_projects_dir(&root)
            .project_thumbnails_file();
        let cache_dir = cache_dir_for(&legacy_path);
        let existing = self
            .thumbnails
            .loaded
            .then(|| self.thumbnails.entries.clone());
        // Shared persisted baseline + save lock: the background save
        // commits the baseline when it writes the cache, so a cancelled
        // scan dropped mid-save cannot leave disk and baseline diverged.
        let persisted = Arc::clone(&self.thumbnails.persisted);
        let save_lock = Arc::clone(&self.thumbnails.save_lock);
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
                        *library
                            .thumbnails
                            .persisted
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                            persisted_records(&cached);
                        library.thumbnails.migrated_from_legacy = migrated;
                        library.thumbnails.release_replaced(window);
                        cx.notify();
                    });
                    (cached, migrated)
                }
            };
            let existing = Arc::new(existing);
            let worker_count = queue_projects.len().min(MAX_THUMBNAIL_WORKERS);
            let (mut scan, jobs) = ThumbnailScan::new(queue_projects);
            let (send, receive) = async_channel::bounded(THUMBNAIL_CHANNEL_CAPACITY);
            let mut workers = Vec::with_capacity(worker_count);
            for _ in 0..worker_count {
                workers.push(executor.spawn(thumbnail_worker(
                    jobs.clone(),
                    root.clone(),
                    Arc::clone(&existing),
                    send.clone(),
                    guard.clone(),
                )));
            }
            drop(jobs);
            drop(send);

            while let Ok(first) = receive.recv().await {
                let mut batch = Vec::new();
                scan.accept(first, &mut batch);
                for message in (1..THUMBNAIL_BATCH_SIZE).map_while(|_| receive.try_recv().ok()) {
                    scan.accept(message, &mut batch);
                }
                if !batch.is_empty()
                    && library
                        .update_in(cx, |library, window, cx| {
                            if library.thumbnails.is_current_scan(&guard) {
                                library.thumbnails.merge_entries(batch);
                                library.thumbnails.release_replaced(window);
                                cx.notify();
                            }
                        })
                        .is_err()
                {
                    guard.store(true, Ordering::Relaxed);
                    break;
                }
                if scan.entries.len() == MAX_ENTRIES || guard.load(Ordering::Relaxed) {
                    break;
                }
            }
            // Wake both idle workers and workers blocked on a result send before joining.
            drop(receive);
            drop(scan.jobs);
            for worker in workers {
                worker.await;
            }
            let scanned = scan.entries;
            // A cancelled scan can leave partial UI updates. Commit against the
            // last persisted records under the save lock, never those live entries.
            let mut saved = false;
            if !guard.load(Ordering::Relaxed) {
                let persisted = Arc::clone(&persisted);
                let save_lock = Arc::clone(&save_lock);
                let entries = scanned.clone();
                let save_cancel = guard.clone();
                saved = executor
                    .spawn(async move {
                        commit_thumbnails_cache(
                            &persisted,
                            &save_lock,
                            &cache_dir,
                            &legacy_path,
                            &projects,
                            migrated_from_legacy,
                            &entries,
                            &save_cancel,
                        )
                    })
                    .await;
            }
            if !guard.load(Ordering::Relaxed) {
                let _ = library.update_in(cx, |library, window, cx| {
                    if library.thumbnails.is_current_scan(&guard) {
                        library.thumbnails.finish_scan(scanned, saved);
                        library.thumbnails.release_replaced(window);
                        library.thumbnails.scan = None;
                        cx.notify();
                    }
                });
            }
        });
        self.thumbnails.scan = Some(Scan {
            cancel,
            _task: task,
        });
    }
}

/// Projects to scan, in the order thumbnails should appear: first the
/// projects whose cards the home screen renders (`rendered_order`, in
/// rendered folder/card order, so top-of-screen cards populate first
/// and hidden collapsed-folder members cannot crowd them out), then the
/// remaining visible projects in display order, then every other
/// project in library order. The queue is deliberately not truncated:
/// `MAX_ENTRIES` caps the thumbnails produced, so projects past that point are
/// still scanned when earlier projects yield no thumbnail.
fn scan_queue(
    projects: &[Project],
    visible: &[&Project],
    rendered_order: &[String],
) -> Vec<Project> {
    let by_id: HashMap<&str, &Project> = projects
        .iter()
        .map(|project| (project.id.as_str(), project))
        .collect();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut queue: Vec<Project> = Vec::new();
    for id in rendered_order {
        if let Some(project) = by_id.get(id.as_str())
            && seen.insert(project.id.as_str())
        {
            queue.push((*project).clone());
        }
    }
    for project in visible {
        if seen.insert(project.id.as_str()) {
            queue.push((*project).clone());
        }
    }
    for project in projects {
        if seen.insert(project.id.as_str()) {
            queue.push(project.clone());
        }
    }
    queue
}

type ThumbnailJob = (usize, Project);
type ThumbnailOutcome = (usize, Option<(String, Thumbnail)>);

/// Keep at most QUEUE_LOOKAHEAD jobs outstanding, including results that
/// finished out of order. Only a contiguous prefix can release more jobs.
/// This keeps the first MAX_ENTRIES successes in display order even if a
/// slow first page finishes after several cache hits.
struct ThumbnailScan {
    jobs: async_channel::Sender<ThumbnailJob>,
    remaining: std::iter::Enumerate<std::vec::IntoIter<Project>>,
    pending: HashMap<usize, Option<(String, Thumbnail)>>,
    next: usize,
    entries: HashMap<String, Thumbnail>,
}

impl ThumbnailScan {
    fn new(projects: Vec<Project>) -> (Self, async_channel::Receiver<ThumbnailJob>) {
        let (jobs, receiver) = async_channel::bounded(QUEUE_LOOKAHEAD);
        let mut scan = Self {
            jobs,
            remaining: projects.into_iter().enumerate(),
            pending: HashMap::new(),
            next: 0,
            entries: HashMap::new(),
        };
        scan.enqueue(QUEUE_LOOKAHEAD);
        (scan, receiver)
    }

    fn enqueue(&mut self, count: usize) {
        // Each admitted result guarantees a free slot, so the UI never waits.
        for job in self.remaining.by_ref().take(count) {
            match self.jobs.try_send(job) {
                Ok(()) => (),
                Err(async_channel::TrySendError::Closed(_)) => break,
                Err(async_channel::TrySendError::Full(_)) => {
                    unreachable!("one free slot per completed job")
                }
            }
        }
        if self.remaining.len() == 0 {
            self.jobs.close();
        }
    }

    fn accept(&mut self, (seq, outcome): ThumbnailOutcome, batch: &mut Vec<(String, Thumbnail)>) {
        if seq < self.next || self.entries.len() == MAX_ENTRIES {
            return;
        }
        self.pending.insert(seq, outcome);
        let start = self.next;
        while self.entries.len() < MAX_ENTRIES {
            let Some(outcome) = self.pending.remove(&self.next) else {
                break;
            };
            self.next += 1;
            if let Some((id, thumbnail)) = outcome {
                self.entries.insert(id.clone(), thumbnail.clone());
                batch.push((id, thumbnail));
            }
        }
        if self.entries.len() == MAX_ENTRIES {
            self.jobs.close();
            self.pending.clear();
        } else {
            self.enqueue(self.next - start);
        }
    }
}

async fn thumbnail_worker(
    jobs: async_channel::Receiver<ThumbnailJob>,
    root: PathBuf,
    existing: Arc<HashMap<String, Thumbnail>>,
    send: async_channel::Sender<ThumbnailOutcome>,
    cancelled: Arc<AtomicBool>,
) {
    while let Ok((seq, project)) = jobs.recv().await {
        if cancelled.load(Ordering::Relaxed) || send.is_closed() {
            break;
        }
        let cached = existing.get(&project.id);
        let outcome = load_thumbnail(&root, &project, cached, &cancelled)
            .unwrap_or_else(|_| cached.cloned())
            .map(|thumbnail| (project.id, thumbnail));
        // Report misses too, or the next result could never advance.
        if send.send((seq, outcome)).await.is_err() {
            break;
        }
    }
}

fn pdf_stamp(root: &Path, project: &Project) -> Option<PdfStamp> {
    if !refract_native::is_project_id(&project.id) {
        return None;
    }
    let build_dir = root.join(&project.id).join(".refract-build");
    let dir_info = fs::symlink_metadata(&build_dir).ok()?;
    if !dir_info.is_dir() || dir_info.file_type().is_symlink() {
        return None;
    }
    let path = build_dir.join("main.pdf");
    let file_info = fs::symlink_metadata(&path).ok()?;
    if !file_info.is_file() || file_info.file_type().is_symlink() {
        return None;
    }
    Some(PdfStamp::from_metadata(&file_info))
}

fn load_thumbnail(
    root: &Path,
    project: &Project,
    existing: Option<&Thumbnail>,
    cancelled: &AtomicBool,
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
    // Recheck cancellation immediately before submitting the render: on
    // Windows every PDF job shares one FIFO worker, so a render queued
    // after the user opened a project would sit ahead of the
    // interactive request that follows.
    if cancelled.load(Ordering::Relaxed) {
        return Ok(None);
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
        cancelled,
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
    _cancelled: &AtomicBool,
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

/// Serializes thumbnail renders on Windows, where every PDF job shares
/// one FIFO worker thread (`pdf_view::windows_pdf`): without it, each
/// of the scan workers could queue a render ahead of an interactive
/// PDF request. The portable renderers used elsewhere already run
/// concurrent workers of their own, so thumbnails stay parallel there.
#[cfg(all(
    windows,
    not(all(
        any(target_os = "linux", target_os = "macos"),
        feature = "portable-pdf"
    ))
))]
static WINDOWS_THUMBNAIL_RENDER: Mutex<()> = Mutex::new(());

#[cfg(not(all(
    any(target_os = "linux", target_os = "macos"),
    feature = "portable-pdf"
)))]
fn rasterize_thumbnail(
    pdf: Arc<Vec<u8>>,
    request: PageRequest,
    _cancelled: &AtomicBool,
) -> io::Result<(Arc<RenderImage>, Vec<u8>)> {
    // The lock scopes only the dispatch into the FIFO PDF worker:
    // workers queued on it passed the pre-render recheck in
    // `load_thumbnail` before cancellation landed, so recheck with the
    // lock held and bail instead of submitting a stale render. PNG
    // encoding below runs unlocked so the next thumbnail can dispatch
    // while this one encodes.
    let page = {
        #[cfg(windows)]
        let _render_guard = WINDOWS_THUMBNAIL_RENDER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        #[cfg(windows)]
        if _cancelled.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Thumbnail scan cancelled",
            ));
        }
        super::pdf_view::raster_pdf_bytes(pdf, request)?
    };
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

/// The persisted baseline for `entries`: just their records, sharing the
/// `Arc<ThumbnailRecord>`s so no image or PNG bytes are retained.
fn persisted_records(
    entries: &HashMap<String, Thumbnail>,
) -> HashMap<String, Arc<ThumbnailRecord>> {
    entries
        .iter()
        .map(|(id, thumbnail)| (id.clone(), Arc::clone(&thumbnail.record)))
        .collect()
}

fn should_save_cache(
    migrated_from_legacy: bool,
    previous: &HashMap<String, Arc<ThumbnailRecord>>,
    current: &HashMap<String, Thumbnail>,
) -> bool {
    migrated_from_legacy || cache_changed(previous, current)
}

/// Serialize and commit one cache save on the background thread doing
/// the writing. The save lock serializes saves across refreshes, and
/// the persisted baseline advances in this same operation exactly when
/// `save_cache` succeeds — independently of the cancellable UI task
/// awaiting the result. A scan cancelled before the lock is taken (or
/// while queued on it) bails before writing; a scan cancelled mid-write
/// still finishes the write and the baseline commit together, so the
/// disk and the baseline can never diverge the way a dropped UI task
/// recording success afterwards could leave them. The save-or-skip
/// decision is made here, after acquiring the lock and re-reading the
/// baseline: an older cancelled scan may still be committing newer
/// thumbnails when this scan finishes, and a decision taken against a
/// pre-lock snapshot could skip the save this scan needs, leaving the
/// older scan's commit as the last write.
#[allow(clippy::too_many_arguments)]
fn commit_thumbnails_cache(
    persisted: &Arc<Mutex<HashMap<String, Arc<ThumbnailRecord>>>>,
    save_lock: &Mutex<()>,
    cache_dir: &Path,
    legacy_path: &Path,
    projects: &[Project],
    rewrite_pngs: bool,
    entries: &HashMap<String, Thumbnail>,
    cancelled: &AtomicBool,
) -> bool {
    let _save_guard = save_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if cancelled.load(Ordering::Relaxed) {
        return false;
    }
    let previous = persisted
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if !should_save_cache(rewrite_pngs, &previous, entries) {
        return false;
    }
    if save_cache(
        cache_dir,
        legacy_path,
        projects,
        rewrite_pngs,
        &previous,
        entries,
    )
    .is_err()
    {
        return false;
    }
    *persisted
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = persisted_records(entries);
    true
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
    previous: &HashMap<String, Arc<ThumbnailRecord>>,
    current: &HashMap<String, Thumbnail>,
) -> bool {
    previous.len() != current.len()
        || current.iter().any(|(id, value)| {
            previous
                .get(id)
                .is_none_or(|previous| previous.as_ref() != value.record.as_ref())
        })
}

/// Persist the split cache. Index records are tiny, so the index is rewritten
/// whenever anything changed; a project's PNG file is only rewritten when its
/// PNG digest changed (or the file is missing), so updating one thumbnail does
/// not rewrite the other projects' PNGs, and a metadata-only record change
/// (same PNG) rewrites the index without touching the PNG file. While a
/// legacy migration is pending (`rewrite_pngs`) every PNG is rewritten: a
/// previous save may have failed after its entries were already published as
/// the in-memory baseline, and digest equality with that baseline must not
/// skip a PNG whose write never reached disk. Per-PNG writes flush and
/// persist without `sync_all` (the index keeps it as the commit point); a
/// crash that loses a PNG is caught by the index `png_digest` check on load.
fn save_cache(
    cache_dir: &Path,
    legacy_path: &Path,
    projects: &[Project],
    rewrite_pngs: bool,
    previous: &HashMap<String, Arc<ThumbnailRecord>>,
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
            .is_none_or(|previous| previous.png_digest != thumbnail.record.png_digest);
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
mod tests;
