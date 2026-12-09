use crate::asset_image::frame_image;
use gpui::{Pixels, RenderImage, px};
use image::RgbaImage;
use katex_native::{Color, katex::KatexContext, layout, raster::rasterize};
use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    sync::{Arc, LazyLock, Mutex, OnceLock},
};

const SCALE: f64 = 2.0;

/// Upper bound on rasterized formulas retained for reuse across re-renders.
/// One reply may render at most 32 formulas, so this keeps several replies'
/// worth of GPU textures alive without letting the cache grow without bound.
pub(super) const MAX_CACHED_MATH_IMAGES: usize = 256;

#[derive(Clone)]
pub(super) struct MathImage {
    pub image: Arc<RenderImage>,
    pub width: Pixels,
    pub height: Pixels,
    pub depth: Pixels,
}

pub(super) fn render(
    context: &KatexContext,
    tex: &str,
    display: bool,
    font_size: f64,
    color: u32,
) -> Option<MathImage> {
    let layout = layout(context, tex, display).ok()?;
    let font = font_size * SCALE;
    let width = layout.width * font;
    let height = (layout.height + layout.depth) * font;
    if !(0.0..=4096.0).contains(&width) || !(0.0..=1024.0).contains(&height) {
        return None;
    }
    let [_, r, g, b] = color.to_be_bytes();
    let pixels = rasterize(&layout, font, Color { r, g, b, a: 255 })?;
    let buffer = RgbaImage::from_raw(pixels.width, pixels.height, pixels.rgba)?;
    Some(MathImage {
        image: frame_image(buffer),
        width: px(pixels.width as f32 / SCALE as f32),
        height: px(pixels.height as f32 / SCALE as f32),
        depth: px((layout.depth * font_size) as f32),
    })
}

/// Key of one cached raster. The TeX is hashed rather than stored in the key
/// so lookups never need to allocate; the entry keeps the source text so a
/// hash collision can be detected and treated as a miss instead of silently
/// showing the wrong formula.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct MathCacheKey {
    tex_hash: u64,
    display: bool,
    font_size_bits: u64,
    color: u32,
}

fn math_cache_key(tex: &str, display: bool, font_size: f64, color: u32) -> MathCacheKey {
    let mut hasher = DefaultHasher::new();
    tex.hash(&mut hasher);
    MathCacheKey {
        tex_hash: hasher.finish(),
        display,
        font_size_bits: font_size.to_bits(),
        color,
    }
}

struct MathCacheEntry {
    tex: String,
    image: MathImage,
    /// Monotonic stamp of the last access. The smallest stamp in the cache
    /// is the least-recently-used entry, so a hit only has to restamp its
    /// own entry instead of moving it in an ordered queue.
    access_tick: u64,
}

/// Bounded LRU cache of rendered formulas. Evicted (or collision-replaced)
/// images are queued in `pending_drops`; the caller owns a `Window` and must
/// hand exclusively owned ones to `window.drop_image` so their GPU textures
/// are released. Images still referenced by visible reply parts stay queued
/// (and keep their texture) until those parts are dropped.
struct MathImageCache {
    capacity: usize,
    entries: HashMap<MathCacheKey, MathCacheEntry>,
    next_tick: u64,
    pending_drops: Vec<Arc<RenderImage>>,
}

impl MathImageCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::new(),
            next_tick: 1,
            pending_drops: Vec::new(),
        }
    }

    fn get(&mut self, key: MathCacheKey, tex: &str) -> Option<MathImage> {
        if self.entries.get(&key).map(|entry| entry.tex.as_str()) != Some(tex) {
            return None;
        }
        let tick = self.stamp();
        let entry = self.entries.get_mut(&key).expect("entry checked above");
        entry.access_tick = tick;
        Some(entry.image.clone())
    }

    fn insert(&mut self, key: MathCacheKey, tex: &str, image: MathImage) {
        let tick = self.stamp();
        if let Some(replaced) = self.entries.insert(
            key,
            MathCacheEntry {
                tex: tex.to_owned(),
                image,
                access_tick: tick,
            },
        ) {
            self.pending_drops.push(replaced.image.image);
        }
        while self.entries.len() > self.capacity {
            let Some((oldest, _)) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.access_tick)
                .map(|(key, _)| (*key, ()))
            else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.pending_drops.push(evicted.image.image);
            }
        }
    }

    fn stamp(&mut self) -> u64 {
        let tick = self.next_tick;
        self.next_tick = self.next_tick.wrapping_add(1).max(1);
        tick
    }

    /// Removes only the pending drops whose image is now exclusively owned
    /// by the queue (`strong_count == 1`): no parsed reply part references
    /// them anymore, so dropping their GPU texture cannot blank a formula
    /// that is still on screen. Still-referenced images stay queued and are
    /// reconsidered on the next call.
    fn take_exclusive_pending_drops(&mut self) -> Vec<Arc<RenderImage>> {
        let mut drops = Vec::new();
        self.pending_drops.retain(|image| {
            if Arc::strong_count(image) == 1 {
                drops.push(image.clone());
                false
            } else {
                true
            }
        });
        drops
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Built once process-wide and reused for every formula, mirroring the
/// outline pane's shared context. KaTeX layout and rasterization can now
/// run on background threads; the mutex-guarded cache below is the only
/// shared mutable state those renders touch.
static SHARED_KATEX_CONTEXT: LazyLock<Arc<OnceLock<Arc<KatexContext>>>> =
    LazyLock::new(|| Arc::new(OnceLock::new()));
static MATH_IMAGE_CACHE: LazyLock<Mutex<MathImageCache>> =
    LazyLock::new(|| Mutex::new(MathImageCache::new(MAX_CACHED_MATH_IMAGES)));

fn shared_katex_context() -> Arc<KatexContext> {
    SHARED_KATEX_CONTEXT
        .get_or_init(|| Arc::new(KatexContext::default()))
        .clone()
}

fn lock_cache() -> std::sync::MutexGuard<'static, MathImageCache> {
    MATH_IMAGE_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Render a formula through the shared context and the LRU cache, so repeat
/// renders of the same TeX (streaming re-parses, unrelated frame updates)
/// reuse the already-rasterized image instead of laying it out again. The
/// cache lock is never held across layout/rasterization: a miss renders
/// unlocked and only then inserts, so concurrent background renders of
/// other formulas are not serialized behind this one. Two threads racing
/// the same TeX may both rasterize; the second insert replaces (and queues
/// for dropping) the first, which the exclusive-drop drain handles.
pub(super) fn render_cached(
    tex: &str,
    display: bool,
    font_size: f64,
    color: u32,
) -> Option<MathImage> {
    let key = math_cache_key(tex, display, font_size, color);
    if let Some(image) = lock_cache().get(key, tex) {
        return Some(image);
    }
    let context = shared_katex_context();
    let image = render(&context, tex, display, font_size, color)?;
    lock_cache().insert(key, tex, image.clone());
    Some(image)
}

/// Images evicted from the cache that nothing references anymore. The
/// rendering caller passes each one to `window.drop_image` to release its
/// GPU texture. Images still held by visible reply parts are retained in
/// the queue and reported by a later call, once their parts are dropped.
/// This only drains queue bookkeeping; it is called on the UI thread,
/// which owns the `Window` the drops go to.
pub(super) fn take_exclusive_pending_image_drops() -> Vec<Arc<RenderImage>> {
    lock_cache().take_exclusive_pending_drops()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn fake_image() -> MathImage {
        MathImage {
            image: frame_image(RgbaImage::from_pixel(1, 1, Rgba([0, 0, 0, 255]))),
            width: px(1.),
            height: px(1.),
            depth: px(0.),
        }
    }

    fn key(tex: &str) -> MathCacheKey {
        math_cache_key(tex, false, 13.0, 0x27272a)
    }

    #[test]
    fn cache_evicts_the_least_recently_used_entry_and_queues_its_drop() {
        let mut cache = MathImageCache::new(2);
        let (a, b, c) = (fake_image(), fake_image(), fake_image());
        cache.insert(key("a"), "a", a.clone());
        cache.insert(key("b"), "b", b.clone());
        // Touching `a` makes `b` the least-recently-used entry.
        assert!(cache.get(key("a"), "a").is_some());

        cache.insert(key("c"), "c", c);

        assert_eq!(cache.len(), 2);
        assert!(cache.get(key("b"), "b").is_none());
        let a_hit = cache.get(key("a"), "a").expect("a survives eviction");
        assert!(Arc::ptr_eq(&a_hit.image, &a.image));
        // `b` is still referenced here (standing in for a visible reply
        // part), so its texture must not be dropped yet.
        let b_ptr = Arc::as_ptr(&b.image);
        assert!(cache.take_exclusive_pending_drops().is_empty());
        drop(b);
        let drops = cache.take_exclusive_pending_drops();
        assert_eq!(drops.len(), 1);
        assert!(std::ptr::eq(drops[0].as_ref(), b_ptr));
        assert!(cache.take_exclusive_pending_drops().is_empty());
    }

    #[test]
    fn cache_treats_a_tex_hash_collision_as_a_miss_and_drops_the_replaced_image() {
        let mut cache = MathImageCache::new(4);
        let (first, second) = (fake_image(), fake_image());
        let shared_key = key("alpha");
        cache.insert(shared_key, "alpha", first.clone());
        cache.insert(shared_key, "beta", second.clone());

        // The entry now holds `beta`; looking up `alpha` under the colliding
        // key must not return the wrong raster.
        assert!(cache.get(shared_key, "alpha").is_none());
        let hit = cache
            .get(shared_key, "beta")
            .expect("replacement entry is served");
        assert!(Arc::ptr_eq(&hit.image, &second.image));
        // Still referenced by the caller, so not yet droppable.
        assert!(cache.take_exclusive_pending_drops().is_empty());
        let first_ptr = Arc::as_ptr(&first.image);
        drop(first);
        let drops = cache.take_exclusive_pending_drops();
        assert_eq!(drops.len(), 1);
        assert!(std::ptr::eq(drops[0].as_ref(), first_ptr));
    }

    #[test]
    fn render_cached_reuses_one_raster_per_key() {
        let tex = r"x_cached_shared^2";
        let first = render_cached(tex, false, 13.0, 0x27272a).expect("renders");
        let second = render_cached(tex, false, 13.0, 0x27272a).expect("cache hit");
        assert!(Arc::ptr_eq(&first.image, &second.image));
        assert_eq!(first.width, second.width);
        assert_eq!(first.height, second.height);

        // Display mode, font size, and colour are part of the key.
        let other_color = render_cached(tex, false, 13.0, 0xffffff).expect("renders");
        assert!(!Arc::ptr_eq(&first.image, &other_color.image));
        let display = render_cached(tex, true, 13.0, 0x27272a).expect("renders");
        assert!(!Arc::ptr_eq(&first.image, &display.image));
        let larger = render_cached(tex, false, 26.0, 0x27272a).expect("renders");
        assert!(!Arc::ptr_eq(&first.image, &larger.image));
    }

    #[test]
    fn render_cached_is_usable_from_many_background_threads() {
        let tex = r"x_cached_background_threads^2";
        let results: Vec<_> = std::thread::scope(|scope| {
            (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        render_cached(tex, false, 13.0, 0x27272a).expect("background render")
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|handle| handle.join().expect("background thread"))
                .collect()
        });
        // Every thread got a valid raster for the same key, and once the
        // racing inserts settle, later renders reuse the surviving one.
        let settled = render_cached(tex, false, 13.0, 0x27272a).expect("settled render");
        assert!(
            results
                .iter()
                .any(|image| Arc::ptr_eq(&image.image, &settled.image))
        );
        assert_eq!(settled.width, results[0].width);
    }
}
