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
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_ENTRIES: usize = 60;
const CACHE_BYTES: usize = 2_000_000;
const MAX_PNG_BYTES: u64 = 4_000_000;
const RASTER_LIMIT: u32 = 320;
const INDEX_FILE: &str = "index.json";
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
/// Upper bound on the background thumbnail workers pulling from the scan
/// queue; see `thumbnail_worker_count`.
const MAX_THUMBNAIL_WORKERS: usize = 4;
/// Bounded result channel between the workers and the UI drain task, so a
/// fast scan cannot queue unbounded thumbnails ahead of the UI.
const THUMBNAIL_CHANNEL_CAPACITY: usize = 8;
/// Results merged (and notified) per batch on the UI task while a scan
/// streams in, so cards populate progressively.
const THUMBNAIL_BATCH_SIZE: usize = 4;
/// How far past the collector's queue-order frontier workers may claim
/// projects. A slow queue head otherwise lets the other workers process
/// the whole library into the collector's pending map before the cap
/// frontier advances; the window bounds that run-ahead (and the
/// rendered images held pending) while still overlapping rasterizes.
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
            // Bounded worker pool on the background executor, mirroring
            // `refresh_file_thumbnails`: workers pull projects from the
            // shared queue in scan order and stream finished thumbnails
            // over a bounded channel; this task merges small batches into
            // the live entries as they arrive instead of waiting for the
            // whole scan.
            let existing = Arc::new(existing);
            let worker_count = thumbnail_worker_count(queue_projects.len());
            let claim = QueueClaim::new(queue_projects);
            let (send, receive) = async_channel::bounded(THUMBNAIL_CHANNEL_CAPACITY);
            // Produced-thumbnail cap (`MAX_ENTRIES`), distinct from the
            // cancellation guard, applied in queue order below: hitting
            // it stops the workers, but the scan still counts as
            // completed, so the cache save and `finish_scan` still run.
            // Workers may claim at most QUEUE_LOOKAHEAD sequences past
            // the collector frontier, so a slow queue head cannot let
            // them process the whole library into `pending`.
            let limit_reached = Arc::new(AtomicBool::new(false));
            // Lookahead permits: workers await one before claiming, the
            // collector returns one per frontier-advanced sequence, and
            // closing the sender wakes permit waiters on cancellation,
            // cap, or collector exit. Awaiting (never spinning) keeps
            // small background pools from starving the queue-head worker
            // whose outcome the frontier is waiting on.
            let (permit_send, permit_receive) = async_channel::bounded(QUEUE_LOOKAHEAD);
            for _ in 0..QUEUE_LOOKAHEAD {
                let _ = permit_send.try_send(());
            }
            let mut permit_send = Some(permit_send);
            let mut workers = Vec::with_capacity(worker_count);
            for _ in 0..worker_count {
                workers.push(executor.spawn(thumbnail_worker(
                    claim.clone(),
                    permit_receive.clone(),
                    root.clone(),
                    Arc::clone(&existing),
                    send.clone(),
                    guard.clone(),
                    Arc::clone(&limit_reached),
                )));
            }
            drop(send);
            let mut scanned: HashMap<String, Thumbnail> = HashMap::new();
            // Outcomes are admitted through a contiguous frontier from
            // queue sequence 0, so the cap selects the first
            // MAX_ENTRIES successful results in queue order — a fast
            // cached thumbnail from deep in the queue cannot take the
            // last slot from a slower rendered card ahead of it. Every
            // popped sequence reports exactly once (workers send an
            // outcome for failures too), so the frontier never stalls
            // on a missing sequence; it releases in batches as the
            // frontier advances, keeping the streaming merge.
            let mut pending: HashMap<usize, Option<(String, Thumbnail)>> = HashMap::new();
            let mut next_seq = 0usize;
            while let Ok(first) = receive.recv().await {
                pending.insert(first.0, first.1);
                for message in (0..THUMBNAIL_BATCH_SIZE - 1).map_while(|_| receive.try_recv().ok())
                {
                    pending.insert(message.0, message.1);
                }
                let mut batch: Vec<(String, Thumbnail)> = Vec::new();
                let frontier_before = next_seq;
                while let Some(outcome) = pending.remove(&next_seq) {
                    next_seq += 1;
                    if let Some((id, thumbnail)) = outcome
                        && scanned.len() < MAX_ENTRIES
                    {
                        scanned.insert(id.clone(), thumbnail.clone());
                        batch.push((id, thumbnail));
                    }
                    if scanned.len() >= MAX_ENTRIES {
                        limit_reached.store(true, Ordering::Relaxed);
                        // Wake permit waiters; they also see the flag.
                        drop(permit_send.take());
                    }
                }
                claim
                    .pop_limit
                    .store(next_seq + QUEUE_LOOKAHEAD, Ordering::Relaxed);
                // Replenish one permit per frontier-advanced sequence.
                // Outstanding permits (channel tokens + claimed-not-yet-
                // returned) never exceed QUEUE_LOOKAHEAD total, so the
                // bounded channel always has room for a returned permit.
                if let Some(sender) = &permit_send {
                    for _ in frontier_before..next_seq {
                        let _ = sender.try_send(());
                    }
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
                    // Release any workers waiting on lookahead permits.
                    limit_reached.store(true, Ordering::Relaxed);
                    drop(permit_send.take());
                    break;
                }
            }
            // Close the permit channel before awaiting the workers, so
            // any still waiting for a permit wake and exit instead of
            // deadlocking the join. Dropping the result receiver then
            // fails workers blocked on a send; together with the stop
            // flags this stops every worker promptly on cancellation,
            // cap, or collector exit.
            drop(permit_send.take());
            drop(receive);
            for worker in workers {
                worker.await;
            }
            // Persist the split cache only once the scan completed without
            // cancellation. The commit takes no pre-lock snapshot
            // decision: inside the save lock it re-reads the persisted
            // baseline (not the live entries, which may hold a cancelled
            // scan's partial merges that never reached disk), decides
            // save-or-skip against that current baseline, and advances
            // it in the same operation, so even a save that finishes
            // after this task is dropped (cancellation mid-save) leaves
            // disk and baseline in agreement, and a newer scan queued
            // behind an older cancelled scan's commit re-decides against
            // the baseline that commit leaves. A scan cancelled before
            // the save keeps its partial merges and the
            // pending-migration flag for the next refresh.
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
/// `MAX_ENTRIES` caps the thumbnails produced (enforced by the drain
/// via `limit_reached`), so projects past that point in the library are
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

/// Workers for a scan queue: none for an empty queue, otherwise 2 up to
/// `MAX_THUMBNAIL_WORKERS`, so short queues still overlap the first
/// rasterizes instead of streaming strictly one card at a time.
fn thumbnail_worker_count(queue_len: usize) -> usize {
    if queue_len == 0 {
        0
    } else {
        queue_len.clamp(2, MAX_THUMBNAIL_WORKERS)
    }
}

/// One worker's outcome for a queued project: its queue sequence plus
/// the thumbnail it produced, if any. Every popped sequence is reported
/// exactly once so the collector can admit results in queue order.
type ThumbnailOutcome = (usize, Option<(String, Thumbnail)>);

/// Shared scan queue with claim state: workers claim sequences through
/// `next_index`, at most up to `pop_limit` (collector frontier +
/// `QUEUE_LOOKAHEAD`).
#[derive(Clone)]
struct QueueClaim {
    projects: Arc<Vec<Project>>,
    next_index: Arc<AtomicUsize>,
    pop_limit: Arc<AtomicUsize>,
}

impl QueueClaim {
    fn new(projects: Vec<Project>) -> Self {
        Self {
            projects: Arc::new(projects),
            next_index: Arc::new(AtomicUsize::new(0)),
            pop_limit: Arc::new(AtomicUsize::new(QUEUE_LOOKAHEAD)),
        }
    }

    /// Claim the next queue sequence within the lookahead window ahead
    /// of the collector's frontier. Returns `None` when the queue is
    /// exhausted, the scan was cancelled, or the produced thumbnail cap
    /// was reached. The synchronous pool's dedicated threads spin here
    /// until the collector recomputes `pop_limit` from the advanced
    /// frontier (or a stop flag lands); the async worker instead awaits
    /// a lookahead permit before claiming, so it never spins inside a
    /// poll. Either way the sequence at the window frontier is always
    /// already claimed by another worker, so admission cannot deadlock
    /// behind the window.
    fn claim(&self, cancelled: &AtomicBool, limit_reached: &AtomicBool) -> Option<usize> {
        loop {
            if cancelled.load(Ordering::Relaxed) || limit_reached.load(Ordering::Relaxed) {
                return None;
            }
            let seq = self.next_index.load(Ordering::Relaxed);
            if seq >= self.projects.len() {
                return None;
            }
            if seq >= self.pop_limit.load(Ordering::Relaxed) {
                std::thread::yield_now();
                continue;
            }
            if self
                .next_index
                .compare_exchange_weak(seq, seq + 1, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return Some(seq);
            }
        }
    }
}

async fn thumbnail_worker(
    claim: QueueClaim,
    permits: async_channel::Receiver<()>,
    root: PathBuf,
    existing: Arc<HashMap<String, Thumbnail>>,
    send: async_channel::Sender<ThumbnailOutcome>,
    cancelled: Arc<AtomicBool>,
    limit_reached: Arc<AtomicBool>,
) {
    loop {
        if cancelled.load(Ordering::Relaxed)
            || limit_reached.load(Ordering::Relaxed)
            || send.is_closed()
        {
            break;
        }
        // Await a lookahead permit instead of spinning at the window:
        // spinning inside a poll can occupy every background-executor
        // thread on a small pool and starve the very worker whose
        // outcome the frontier is waiting on. The collector replenishes
        // one permit per admitted sequence and closes the channel on
        // cancellation, cap, or exit, waking permit waiters with Err.
        if permits.recv().await.is_err() {
            break;
        }
        let Some(seq) = claim.claim(&cancelled, &limit_reached) else {
            break;
        };
        let project = &claim.projects[seq];
        let outcome = load_queued_thumbnail(&root, project, &existing, &cancelled, &load_thumbnail)
            .map(|thumbnail| (project.id.clone(), thumbnail));
        if send.send((seq, outcome)).await.is_err() {
            break;
        }
    }
}

/// Load one queued project's thumbnail, falling back to its cached entry
/// when the load fails (matching the pre-pool sequential scan).
fn load_queued_thumbnail<F>(
    root: &Path,
    project: &Project,
    existing: &HashMap<String, Thumbnail>,
    cancelled: &AtomicBool,
    load: &F,
) -> Option<Thumbnail>
where
    F: Fn(&Path, &Project, Option<&Thumbnail>, &AtomicBool) -> io::Result<Option<Thumbnail>>,
{
    let cached = existing.get(&project.id);
    load(root, project, cached, cancelled).unwrap_or_else(|_| cached.cloned())
}

/// Synchronous worker-pool scan for the tests (which have no GPUI
/// executor to drive the async workers deterministically). Production
/// refresh uses `thumbnail_worker` on the background executor and
/// streams the same per-project results to the UI; both drivers share
/// `QueueClaim`/`load_queued_thumbnail`, the stop flags, the lookahead
/// window, and queue-order cap admission, differing only in the result
/// transport.
#[cfg(all(test, feature = "ui-tests"))]
fn load_project_thumbnails(
    root: &Path,
    projects: &[Project],
    existing: &HashMap<String, Thumbnail>,
    cancelled: &AtomicBool,
) -> HashMap<String, Thumbnail> {
    load_project_thumbnails_with(root, projects.to_vec(), existing, cancelled, load_thumbnail)
}

#[cfg(all(test, feature = "ui-tests"))]
fn load_project_thumbnails_with<F>(
    root: &Path,
    projects: Vec<Project>,
    existing: &HashMap<String, Thumbnail>,
    cancelled: &AtomicBool,
    load: F,
) -> HashMap<String, Thumbnail>
where
    F: Fn(&Path, &Project, Option<&Thumbnail>, &AtomicBool) -> io::Result<Option<Thumbnail>> + Sync,
{
    let worker_count = thumbnail_worker_count(projects.len());
    let claim = QueueClaim::new(projects);
    let (send, receive) = std::sync::mpsc::sync_channel(THUMBNAIL_CHANNEL_CAPACITY);
    // Produced-thumbnail cap, distinct from cancellation, applied in
    // queue order: outcomes are admitted only through a contiguous
    // frontier from sequence 0, so a fast late arrival cannot take a
    // slot from a slower earlier project. Workers stop claiming once
    // the frontier admits MAX_ENTRIES thumbnails, and may claim at
    // most QUEUE_LOOKAHEAD sequences past the frontier.
    let limit_reached = Arc::new(AtomicBool::new(false));
    let mut entries = HashMap::new();
    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let send = send.clone();
            let claim = claim.clone();
            let load = &load;
            let limit_reached = Arc::clone(&limit_reached);
            scope.spawn(move || {
                while let Some(seq) = claim.claim(cancelled, &limit_reached) {
                    let project = &claim.projects[seq];
                    let outcome = load_queued_thumbnail(root, project, existing, cancelled, load)
                        .map(|thumbnail| (project.id.clone(), thumbnail));
                    if send.send((seq, outcome)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(send);
        let mut pending: HashMap<usize, Option<(String, Thumbnail)>> = HashMap::new();
        let mut next_seq = 0usize;
        while let Ok((seq, outcome)) = receive.recv() {
            pending.insert(seq, outcome);
            while let Some(outcome) = pending.remove(&next_seq) {
                next_seq += 1;
                if let Some((id, thumbnail)) = outcome
                    && entries.len() < MAX_ENTRIES
                {
                    entries.insert(id, thumbnail);
                }
                if entries.len() >= MAX_ENTRIES {
                    limit_reached.store(true, Ordering::Relaxed);
                }
            }
            claim
                .pop_limit
                .store(next_seq + QUEUE_LOOKAHEAD, Ordering::Relaxed);
            if entries.len() >= MAX_ENTRIES {
                break;
            }
        }
        // Drop the receiver before the scope joins the workers, so a
        // worker blocked on a full channel fails its send and exits
        // instead of hanging a cancelled scan.
        drop(receive);
    });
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

        let loaded = load_thumbnail(
            &projects,
            &project,
            Some(&thumbnail),
            &AtomicBool::new(false),
        )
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
        let loaded = load_thumbnail(
            &projects,
            &project,
            Some(&thumbnail),
            &AtomicBool::new(false),
        )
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
        assert!(should_save_cache(
            from_legacy,
            &persisted_records(&migrated),
            &migrated
        ));
        assert!(!should_save_cache(
            false,
            &persisted_records(&migrated),
            &migrated
        ));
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
            &persisted_records(&migrated),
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
            &persisted_records(&reloaded),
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
            &persisted_records(&reloaded),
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
        assert!(should_save_cache(
            migrated,
            &persisted_records(&entries),
            &entries
        ));
        save_cache(
            &cache_dir,
            &legacy_path,
            &[],
            migrated,
            &persisted_records(&entries),
            &entries,
        )
        .unwrap();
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
        // refresh would: digest equality alone would skip the PNG, but the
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
            &persisted_records(&entries),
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

    fn fake_thumbnail(project: &Project) -> Thumbnail {
        let png = encode_thumbnail_png(&[255, 0, 0, 255], 1, 1, false).unwrap();
        Thumbnail {
            record: Arc::new(ThumbnailRecord {
                id: project.id.clone(),
                digest: [7u8; 32],
                mtime_secs: 1,
                mtime_nanos: 0,
                byte_len: 1,
                png_digest: *blake3::hash(&png).as_bytes(),
            }),
            image: asset_image::frame_image(image::RgbaImage::new(1, 1)),
            png: Arc::from(png),
        }
    }

    #[test]
    fn scan_queue_puts_rendered_projects_first_without_truncating_the_queue() {
        let profile = tempfile::tempdir().unwrap();
        let projects_dir = profile.path().join("projects");
        let projects: Vec<Project> = (0..MAX_ENTRIES + 5)
            .map(|index| create_project(&projects_dir, &format!("Project {index}")).unwrap())
            .collect();
        // Display order interleaves projects hidden in collapsed folders
        // (here projects[0] and projects[1]); only projects[2] and the
        // last project are rendered as cards.
        let visible: Vec<&Project> = vec![
            projects.last().unwrap(),
            &projects[0],
            &projects[1],
            &projects[2],
        ];
        let rendered = vec![projects[2].id.clone(), projects.last().unwrap().id.clone()];
        let queue = scan_queue(&projects, &visible, &rendered);
        // The queue is not truncated: MAX_ENTRIES caps the thumbnails
        // produced, so projects deep in the library stay scannable when
        // earlier ones yield no thumbnail.
        assert_eq!(queue.len(), projects.len());
        assert_eq!(queue[0].id, projects[2].id);
        assert_eq!(queue[1].id, projects.last().unwrap().id);
        // Visible-but-not-rendered projects follow in display order,
        // ahead of the rest of the library.
        assert_eq!(queue[2].id, projects[0].id);
        assert_eq!(queue[3].id, projects[1].id);
        assert_eq!(queue[4].id, projects[3].id);
        assert_eq!(queue.last().unwrap().id, projects[projects.len() - 2].id);
        let ids: HashSet<&str> = queue.iter().map(|project| project.id.as_str()).collect();
        assert_eq!(
            ids.len(),
            queue.len(),
            "projects must not repeat in the queue"
        );
    }

    /// The produced-thumbnail cap bounds the scan result, not the input
    /// queue: with more projects than the cap, all producing thumbnails,
    /// the pool stops at `MAX_ENTRIES` produced entries (workers already
    /// holding an item may finish one load each, but no further pops).
    #[test]
    fn worker_pool_caps_produced_thumbnails_at_max_entries() {
        let profile = tempfile::tempdir().unwrap();
        let projects_dir = profile.path().join("projects");
        let projects: Vec<Project> = (0..MAX_ENTRIES + 10)
            .map(|index| create_project(&projects_dir, &format!("Project {index}")).unwrap())
            .collect();
        let load_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counting_calls = Arc::clone(&load_calls);
        let scanned = load_project_thumbnails_with(
            &projects_dir,
            projects.clone(),
            &HashMap::new(),
            &AtomicBool::new(false),
            move |_, project, _, _| {
                counting_calls.fetch_add(1, Ordering::Relaxed);
                Ok(Some(fake_thumbnail(project)))
            },
        );
        assert_eq!(scanned.len(), MAX_ENTRIES);
        assert!(
            scanned
                .keys()
                .all(|id| projects.iter().any(|p| &p.id == id))
        );
        assert!(
            load_calls.load(Ordering::Relaxed)
                <= MAX_ENTRIES + QUEUE_LOOKAHEAD + 2 * MAX_THUMBNAIL_WORKERS,
            "workers kept loading past the produced cap: {} calls",
            load_calls.load(Ordering::Relaxed)
        );
    }

    /// The cap selects the first `MAX_ENTRIES` successful results in
    /// queue order, not completion order: the first queued project's
    /// loader blocks until the loader at the edge of the lookahead
    /// window has run, so the intervening projects finish first. The
    /// delayed head must still
    /// be admitted, the fast tail must not take its slot, and workers
    /// must not run unboundedly ahead of the blocked frontier: no
    /// loader at or beyond the lookahead window may run before the
    /// head releases.
    #[test]
    fn produced_cap_applies_in_queue_order_not_completion_order() {
        let profile = tempfile::tempdir().unwrap();
        let projects_dir = profile.path().join("projects");
        let projects: Vec<Project> = (0..MAX_ENTRIES + 10)
            .map(|index| create_project(&projects_dir, &format!("Project {index}")).unwrap())
            .collect();
        let first_id = projects.first().unwrap().id.clone();
        let last_id = projects.last().unwrap().id.clone();
        let first_id_run = first_id.clone();
        let release_id_run = projects[QUEUE_LOOKAHEAD - 1].id.clone();
        let sequences: Arc<HashMap<String, usize>> = Arc::new(
            projects
                .iter()
                .enumerate()
                .map(|(seq, project)| (project.id.clone(), seq))
                .collect(),
        );
        let released = Arc::new(AtomicBool::new(false));
        let releasing = Arc::clone(&released);
        let ran_past_window = Arc::new(AtomicBool::new(false));
        let past_window = Arc::clone(&ran_past_window);
        let scanned = load_project_thumbnails_with(
            &projects_dir,
            projects.clone(),
            &HashMap::new(),
            &AtomicBool::new(false),
            move |_, project, _, _| {
                if project.id == release_id_run {
                    releasing.store(true, Ordering::Relaxed);
                }
                if sequences[&project.id] >= QUEUE_LOOKAHEAD && !released.load(Ordering::Relaxed) {
                    past_window.store(true, Ordering::Relaxed);
                }
                if project.id == first_id_run {
                    // Bounded spin: a broken pool fails the asserts below
                    // instead of hanging the suite.
                    for _ in 0..100_000_000 {
                        if released.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::yield_now();
                    }
                }
                Ok(Some(fake_thumbnail(project)))
            },
        );
        assert_eq!(scanned.len(), MAX_ENTRIES);
        assert!(
            scanned.contains_key(&first_id),
            "delayed queue head was capped out"
        );
        assert!(scanned.contains_key(&projects[MAX_ENTRIES - 1].id));
        assert!(!scanned.contains_key(&projects[MAX_ENTRIES].id));
        assert!(!scanned.contains_key(&last_id));
        assert!(
            !ran_past_window.load(Ordering::Relaxed),
            "workers ran past the lookahead window behind the blocked head"
        );
    }

    /// The save-or-skip decision happens inside the save lock against
    /// the then-current baseline: while an older scan's commit holds
    /// the lock and lands newer thumbnails (B) on disk, a queued commit
    /// whose scan reproduced the old baseline (A) must not skip — its
    /// re-read sees baseline B, so it saves A last, leaving disk and
    /// baseline describing A.
    #[test]
    fn commit_redecides_against_baseline_after_save_lock() {
        let profile = tempfile::tempdir().unwrap();
        let projects_dir = profile.path().join("projects");
        let project = create_project(&projects_dir, "Interleave").unwrap();
        let legacy_path = profile.path().join(".refract-native-thumbnails.json");
        let cache_dir = cache_dir_for(&legacy_path);
        let make_entries = |pixel: [u8; 4], digest: u8| {
            let png = encode_thumbnail_png(&pixel, 1, 1, false).unwrap();
            let thumbnail = Thumbnail {
                record: Arc::new(ThumbnailRecord {
                    id: project.id.clone(),
                    digest: [digest; 32],
                    mtime_secs: 1,
                    mtime_nanos: 0,
                    byte_len: 1,
                    png_digest: *blake3::hash(&png).as_bytes(),
                }),
                image: asset_image::frame_image(image::RgbaImage::new(1, 1)),
                png: Arc::from(png),
            };
            HashMap::from([(project.id.clone(), thumbnail)])
        };
        let entries_a = make_entries([255, 0, 0, 255], 3);
        let entries_b = make_entries([0, 0, 255, 255], 9);

        let thumbnails = ProjectThumbnails::default();
        assert!(commit_thumbnails_cache(
            &thumbnails.persisted,
            &thumbnails.save_lock,
            &cache_dir,
            &legacy_path,
            std::slice::from_ref(&project),
            false,
            &entries_a,
            &AtomicBool::new(false),
        ));

        // Hold the save lock as the older scan's in-progress commit
        // would, then queue this scan's commit of A behind it.
        let save_guard = thumbnails
            .save_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let started = Arc::new(AtomicBool::new(false));
        let started_flag = Arc::clone(&started);
        let queued = std::thread::spawn({
            let persisted = Arc::clone(&thumbnails.persisted);
            let save_lock = Arc::clone(&thumbnails.save_lock);
            let cache_dir = cache_dir.clone();
            let legacy_path = legacy_path.clone();
            let project = project.clone();
            let entries_a = entries_a.clone();
            move || {
                started_flag.store(true, Ordering::Relaxed);
                commit_thumbnails_cache(
                    &persisted,
                    &save_lock,
                    &cache_dir,
                    &legacy_path,
                    std::slice::from_ref(&project),
                    false,
                    &entries_a,
                    &AtomicBool::new(false),
                )
            }
        });
        for _ in 0..100_000_000 {
            if started.load(Ordering::Relaxed) {
                break;
            }
            std::thread::yield_now();
        }
        // The older commit lands B while the queued commit waits.
        save_cache(
            &cache_dir,
            &legacy_path,
            std::slice::from_ref(&project),
            false,
            &persisted_records(&entries_a),
            &entries_b,
        )
        .unwrap();
        *thumbnails
            .persisted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = persisted_records(&entries_b);
        drop(save_guard);

        assert!(
            queued.join().unwrap(),
            "queued commit skipped its needed save"
        );
        let (reloaded, _) = load_cache(&cache_dir, &legacy_path);
        assert_eq!(
            reloaded[&project.id].record.as_ref(),
            entries_a[&project.id].record.as_ref(),
            "the queued scan's commit must be the last write"
        );
        let baseline = thumbnails.persisted.lock().unwrap().clone();
        assert_eq!(
            baseline[&project.id].as_ref(),
            entries_a[&project.id].record.as_ref()
        );
    }

    #[test]
    fn thumbnail_worker_count_stays_bounded() {
        assert_eq!(thumbnail_worker_count(0), 0);
        assert_eq!(thumbnail_worker_count(1), 2);
        assert_eq!(thumbnail_worker_count(3), 3);
        assert_eq!(thumbnail_worker_count(MAX_ENTRIES), MAX_THUMBNAIL_WORKERS);
        assert_eq!(MAX_THUMBNAIL_WORKERS, 4);
    }

    /// A cancelled scan must stop its workers early (the injected loader
    /// flips the cancel flag on its third call, so only the workers
    /// already holding an item can still finish), its partial streamed
    /// merges must leave `migrated_from_legacy` pending and the persisted
    /// baseline unadvanced, and no cache may be written. A following
    /// uncancelled scan then persists a split
    /// cache whose `index.json` records match the published entries and
    /// the per-project PNG files exactly.
    #[test]
    fn cancelled_scan_preserves_pending_migration_and_completed_scan_persists_consistent_index() {
        let profile = tempfile::tempdir().unwrap();
        let projects_dir = profile.path().join("projects");
        let all_projects: Vec<Project> = (0..12)
            .map(|index| create_project(&projects_dir, &format!("Project {index}")).unwrap())
            .collect();

        // Legacy monolithic cache holding only the first project.
        let legacy_path = profile.path().join(".refract-native-thumbnails.json");
        let cache_dir = cache_dir_for(&legacy_path);
        let legacy_thumbnail = fake_thumbnail(&all_projects[0]);
        let legacy = vec![LegacyThumbnailRecord {
            id: all_projects[0].id.clone(),
            digest: [7u8; 32],
            png: STANDARD.encode(&legacy_thumbnail.png),
        }];
        fs::write(&legacy_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let (existing, migrated) = load_cache(&cache_dir, &legacy_path);
        assert!(migrated);
        assert_eq!(existing.len(), 1);

        let mut thumbnails = ProjectThumbnails::default();
        thumbnails.set_entries(existing.clone());
        *thumbnails.persisted.lock().unwrap() = persisted_records(&existing);
        thumbnails.migrated_from_legacy = migrated;
        let legacy_first = existing.get(&all_projects[0].id).cloned();

        // Cancelled scan: the loader cancels on its third call.
        let cancelled = Arc::new(AtomicBool::new(false));
        let load_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cancelling_calls = Arc::clone(&load_calls);
        let cancelling_flag = Arc::clone(&cancelled);
        let partial = load_project_thumbnails_with(
            &projects_dir,
            all_projects.clone(),
            &existing,
            &cancelled,
            move |_, project, _, _| {
                if cancelling_calls.fetch_add(1, Ordering::Relaxed) + 1 >= 3 {
                    cancelling_flag.store(true, Ordering::Relaxed);
                }
                Ok(Some(fake_thumbnail(project)))
            },
        );
        assert!(
            partial.len() < all_projects.len(),
            "cancelled scan must stop early, got {} of {}",
            partial.len(),
            all_projects.len()
        );
        assert!(!partial.is_empty());
        assert!(
            load_calls.load(Ordering::Relaxed) <= 3 + MAX_THUMBNAIL_WORKERS,
            "workers kept loading after cancellation: {} calls",
            load_calls.load(Ordering::Relaxed)
        );

        // The UI task merges streamed batches as they arrive; merging the
        // partial results must not clear the pending migration, must keep
        // every merged entry, and must queue the replaced legacy image
        // for release when its project was rescanned.
        thumbnails.merge_entries(
            partial
                .iter()
                .map(|(id, thumbnail)| (id.clone(), thumbnail.clone()))
                .collect(),
        );
        assert!(thumbnails.migrated_from_legacy);
        assert!(partial.keys().all(|id| thumbnails.entries.contains_key(id)));
        if let (Some(previous), true) = (&legacy_first, partial.contains_key(&all_projects[0].id)) {
            assert!(
                thumbnails
                    .released
                    .iter()
                    .any(|image| Arc::ptr_eq(image, &previous.image)),
                "replaced legacy image was not queued for release"
            );
        }
        // Nothing was persisted for the cancelled scan: the legacy cache
        // is intact, no split index exists yet, the persisted baseline
        // still holds only the legacy entry, and the next refresh still
        // owes a save — against the baseline under both the migration
        // flag and plain record changes. (Against the live entries a
        // rescan that reproduces them would see no change and skip the
        // save forever, leaving the merged thumbnails unpersisted.)
        assert!(legacy_path.exists());
        assert!(!index_path(&cache_dir).exists());
        let baseline = thumbnails.persisted.lock().unwrap().clone();
        assert_eq!(baseline.len(), existing.len());
        assert_eq!(
            baseline[&all_projects[0].id].as_ref(),
            existing[&all_projects[0].id].record.as_ref()
        );
        assert!(!should_save_cache(
            false,
            &persisted_records(&thumbnails.entries),
            &thumbnails.entries
        ));
        assert!(should_save_cache(false, &baseline, &thumbnails.entries));
        assert!(should_save_cache(
            thumbnails.migrated_from_legacy,
            &baseline,
            &thumbnails.entries
        ));
        // A commit whose cancellation flag is already set writes nothing
        // and leaves the baseline untouched (the recheck inside the
        // serialized commit, where a queued save rechecks again).
        assert!(!commit_thumbnails_cache(
            &thumbnails.persisted,
            &thumbnails.save_lock,
            &cache_dir,
            &legacy_path,
            &all_projects,
            thumbnails.migrated_from_legacy,
            &thumbnails.entries,
            &AtomicBool::new(true),
        ));
        assert!(!index_path(&cache_dir).exists());
        assert_eq!(thumbnails.persisted.lock().unwrap().len(), 1);

        // Uncancelled scan to completion, persisted exactly as refresh
        // does: workers see the live entries (partial merges included),
        // the save decision compares against the persisted baseline, and
        // the serialized commit advances it as it writes.
        let scanned = load_project_thumbnails_with(
            &projects_dir,
            all_projects.clone(),
            &thumbnails.entries,
            &AtomicBool::new(false),
            |_, project, _, _| Ok(Some(fake_thumbnail(project))),
        );
        assert_eq!(scanned.len(), all_projects.len());
        let saved = commit_thumbnails_cache(
            &thumbnails.persisted,
            &thumbnails.save_lock,
            &cache_dir,
            &legacy_path,
            &all_projects,
            thumbnails.migrated_from_legacy,
            &scanned,
            &AtomicBool::new(false),
        );
        assert!(saved);
        // The commit advanced the baseline itself, before finish_scan
        // records success on the UI task: a save that finishes after
        // cancellation dropped its UI task still leaves the disk and
        // the baseline in agreement for the next scan.
        let committed = thumbnails.persisted.lock().unwrap().clone();
        assert_eq!(committed.len(), scanned.len());
        assert!(
            scanned
                .iter()
                .all(|(id, thumbnail)| { committed[id].as_ref() == thumbnail.record.as_ref() })
        );
        thumbnails.finish_scan(scanned.clone(), saved);
        assert!(!thumbnails.migrated_from_legacy);
        assert_eq!(thumbnails.entries.len(), scanned.len());
        assert!(scanned.keys().all(|id| thumbnails.entries.contains_key(id)));
        let persisted_after = thumbnails.persisted.lock().unwrap().clone();
        assert_eq!(persisted_after.len(), scanned.len());
        assert!(
            scanned.iter().all(|(id, thumbnail)| {
                persisted_after[id].as_ref() == thumbnail.record.as_ref()
            })
        );

        // index.json, the per-project PNGs, and a cache reload all agree.
        assert!(!legacy_path.exists());
        let records: Vec<ThumbnailRecord> =
            serde_json::from_reader(File::open(index_path(&cache_dir)).unwrap()).unwrap();
        assert_eq!(records.len(), scanned.len());
        for record in &records {
            let expected = &scanned[&record.id];
            assert_eq!(record, &*expected.record);
            let png = fs::read(png_path(&cache_dir, &record.id).unwrap()).unwrap();
            assert_eq!(png.as_slice(), &expected.png[..]);
            assert_eq!(*blake3::hash(&png).as_bytes(), record.png_digest);
        }
        let (reloaded, migrated_after) = load_cache(&cache_dir, &legacy_path);
        assert!(!migrated_after);
        assert_eq!(reloaded.len(), scanned.len());
        for (id, thumbnail) in &scanned {
            assert_eq!(
                reloaded.get(id).unwrap().record.as_ref(),
                thumbnail.record.as_ref()
            );
        }
    }
}
