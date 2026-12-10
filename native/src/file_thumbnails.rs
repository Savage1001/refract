use super::{Library, asset_image};
use gpui::{Context, RenderImage, Task, Window};
use refract_native::{
    ProjectEntry, ProjectFilePath,
    file_preview::{Preview, ThumbnailStamp, inspect_file},
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

const RASTER_SIDE: u32 = 64;
/// Decode thumbnails in parallel only once there is enough pending
/// work to be worth the extra tasks; below this a single worker wins.
const PARALLEL_THUMBNAIL_THRESHOLD: usize = 4;
const MAX_THUMBNAIL_WORKERS: usize = 4;

#[derive(Default)]
pub(super) struct FileThumbnails {
    entries: HashMap<ProjectFilePath, Thumbnail>,
    dirty: bool,
    scan: Option<Task<()>>,
    /// Bumped whenever the cached entries change, so the file-tree pane
    /// can tell (cheaply, from its parent render) that a thumbnail
    /// arrived or was dropped without scanning the tree.
    revision: u64,
}

struct Thumbnail {
    stamp: ThumbnailStamp,
    image: Option<Arc<RenderImage>>,
}

impl FileThumbnails {
    pub(super) fn tree_changed(&mut self) {
        self.scan = None;
        self.dirty = true;
        self.revision = self.revision.wrapping_add(1);
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn get(&self, entry: &ProjectEntry) -> Option<&Arc<RenderImage>> {
        let thumbnail = self.entries.get(&entry.path)?;
        (Some(thumbnail.stamp) == entry.thumbnail_stamp)
            .then_some(thumbnail.image.as_ref())
            .flatten()
    }

    pub(super) fn get_by_stamp(
        &self,
        path: &ProjectFilePath,
        stamp: Option<ThumbnailStamp>,
    ) -> Option<Arc<RenderImage>> {
        let thumbnail = self.entries.get(path)?;
        (Some(thumbnail.stamp) == stamp)
            .then_some(())
            .and_then(|()| thumbnail.image.clone())
    }

    pub(super) fn clear(&mut self, window: &mut Window) {
        self.scan = None;
        self.revision = self.revision.wrapping_add(1);
        for thumbnail in self.entries.drain().map(|(_, thumbnail)| thumbnail) {
            if let Some(image) = thumbnail.image {
                let _ = window.drop_image(image);
            }
        }
    }
}

impl Library {
    pub(super) fn refresh_file_thumbnails(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace_layout.sidebar_collapsed {
            return;
        }
        let Some(selection) = self.selection.as_mut() else {
            return;
        };
        let thumbnails = &mut selection.file_thumbnails;
        if selection.conversation.read(cx).sidebar_open || !std::mem::take(&mut thumbnails.dirty) {
            return;
        }
        let Some(Ok(tree)) = &selection.tree else {
            thumbnails.clear(window);
            return;
        };
        let mut requests = Vec::new();
        collect_images(tree, &mut requests);
        let stamps: HashMap<_, _> = requests
            .iter()
            .map(|(path, stamp)| (path.as_str(), *stamp))
            .collect();
        thumbnails.entries.retain(|path, thumbnail| {
            let keep = stamps.get(path.as_str()) == Some(&thumbnail.stamp);
            if !keep && let Some(image) = thumbnail.image.take() {
                let _ = window.drop_image(image);
            }
            keep
        });
        thumbnails.revision = thumbnails.revision.wrapping_add(1);
        requests.retain(|(path, _)| !thumbnails.entries.contains_key(path));
        if requests.is_empty() {
            return;
        }

        let root = self.projects_dir.clone();
        let project = selection.project.clone();
        let (send, receive) = async_channel::bounded(8);
        let worker_count = if requests.len() > PARALLEL_THUMBNAIL_THRESHOLD {
            MAX_THUMBNAIL_WORKERS
        } else {
            1
        };
        let queue = Arc::new(Mutex::new(requests.into_iter()));
        let mut workers = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let queue = Arc::clone(&queue);
            let send = send.clone();
            let root = root.clone();
            let project = project.clone();
            workers.push(cx.background_executor().spawn(async move {
                loop {
                    if send.is_closed() {
                        break;
                    }
                    let request = queue
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .next();
                    let Some((path, stamp)) = request else {
                        break;
                    };
                    let image = match inspect_file(&root, &project, &path) {
                        Ok(Preview::Image(kind, bytes)) => {
                            asset_image::decode_thumbnail(bytes, kind, RASTER_SIDE).ok()
                        }
                        _ => None,
                    };
                    if send.send((path, Thumbnail { stamp, image })).await.is_err() {
                        break;
                    }
                }
            }));
        }
        drop(send);
        thumbnails.scan = Some(cx.spawn(async move |library, cx| {
            while let Ok((path, thumbnail)) = receive.recv().await {
                let mut batch = vec![(path, thumbnail)];
                batch.extend((0..7).map_while(|_| receive.try_recv().ok()));
                if library
                    .update(cx, |library, cx| {
                        if let Some(selection) = &mut library.selection {
                            let thumbnails = &mut selection.file_thumbnails;
                            let ready =
                                batch.iter().any(|(_, thumbnail)| thumbnail.image.is_some());
                            thumbnails.entries.extend(batch);
                            thumbnails.revision = thumbnails.revision.wrapping_add(1);
                            if ready {
                                selection.notify_file_tree(cx);
                                cx.notify();
                            }
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
            drop(receive);
            for worker in workers {
                worker.await;
            }
            let _ = library.update(cx, |library, _| {
                if let Some(selection) = &mut library.selection {
                    selection.file_thumbnails.scan = None;
                }
            });
        }));
    }
}

fn collect_images(entries: &[ProjectEntry], requests: &mut Vec<(ProjectFilePath, ThumbnailStamp)>) {
    for entry in entries {
        if let Some(stamp) = entry.thumbnail_stamp {
            requests.push((entry.path.clone(), stamp));
        }
        if let Some(children) = &entry.children {
            collect_images(children, requests);
        }
    }
}
