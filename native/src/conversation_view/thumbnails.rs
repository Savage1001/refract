use super::{Attachment, Library, Palette, asset_image, chat_button, read_conversation_image};
use gpui::{
    Context, ObjectFit, RenderImage, SharedString, Task, Window, canvas, div, img, prelude::*, px,
    rgb,
};
use gpui_component::tooltip::Tooltip;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::Arc,
};

// Keep enough pixels for a 90-pixel thumbnail at 2x scale.
const RASTER_SIDE: u32 = 180;

#[derive(Default)]
pub(super) struct ConversationThumbnails {
    visible: HashSet<String>,
    images: HashMap<String, Option<Arc<RenderImage>>>,
    load: Option<Task<()>>,
}

impl ConversationThumbnails {
    pub(super) fn clear(&mut self, window: &mut Window) {
        self.load = None;
        self.visible.clear();
        for image in self.images.drain().filter_map(|(_, image)| image) {
            let _ = window.drop_image(image);
        }
    }
}

pub(super) struct AttachmentPreviews<'a> {
    images: &'a ConversationThumbnails,
    visible: Rc<RefCell<HashSet<String>>>,
}

impl<'a> AttachmentPreviews<'a> {
    pub(super) fn new(images: &'a ConversationThumbnails) -> Self {
        Self {
            images,
            visible: Rc::default(),
        }
    }

    pub(super) fn observe(
        &self,
        panel: gpui::Div,
        library: &Library,
        cx: &Context<Library>,
    ) -> gpui::Div {
        let visible = self.visible.clone();
        let had_visible = !self.images.visible.is_empty();
        let project = library.project_open_sequence;
        let chat = library
            .selection
            .as_ref()
            .map(|selection| selection.conversation.active.clone());
        let library = cx.entity().downgrade();
        panel.on_children_prepainted(move |_, window, cx| {
            let visible = visible.take();
            if !visible.is_empty() || had_visible {
                let library = library.clone();
                let chat = chat.clone();
                window.defer(cx, move |window, cx| {
                    let _ = library.update(cx, |library, cx| {
                        if library.project_open_sequence == project
                            && library
                                .selection
                                .as_ref()
                                .map(|selection| &selection.conversation.active)
                                == chat.as_ref()
                        {
                            library.refresh_conversation_thumbnails(visible, window, cx);
                        }
                    });
                });
            }
        })
    }

    pub(super) fn render(
        &self,
        file: &Attachment,
        palette: Palette,
        cx: &Context<Library>,
    ) -> gpui::Stateful<gpui::Div> {
        let row = div()
            .id(SharedString::from(file.token.clone()))
            .flex_none()
            .text_size(px(12.));
        let image = file
            .token
            .rsplit_once('.')
            .is_some_and(|(_, extension)| matches!(extension, "png" | "jpg" | "jpeg" | "webp"));
        if !image {
            return row.child(file.name.clone());
        }

        let visible = self.visible.clone();
        let token = file.token.clone();
        let row = row.relative().child(
            canvas(
                move |bounds, window, _| {
                    if bounds.intersects(&window.content_mask().bounds) {
                        visible.borrow_mut().insert(token);
                    }
                },
                |_, (), _, _| {},
            )
            .absolute()
            .inset_0(),
        );
        let Some(bitmap) = self.images.images.get(&file.token) else {
            return row.child(
                div()
                    .w(px(92.))
                    .h(px(66.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(rgb(palette.input_border)),
            );
        };
        let Some(bitmap) = bitmap else {
            return row.child(file.name.clone());
        };
        let file = file.clone();
        let label = format!("Preview {}", file.name);
        row.child(
            chat_button(
                "preview-attachment",
                palette,
                cx,
                move |library, window, cx| {
                    library.preview_conversation_image(file.clone(), window, cx);
                },
            )
            .aria_label(label.clone())
            .w(px(92.))
            .h(px(66.))
            .rounded(px(6.))
            .border_1()
            .border_color(rgb(palette.input_border))
            .overflow_hidden()
            .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
            .child(
                img(bitmap.clone())
                    .id("attachment-thumbnail")
                    .w(px(90.))
                    .h(px(64.))
                    .aspect_ratio(90. / 64.)
                    .object_fit(ObjectFit::Cover),
            ),
        )
    }
}

impl Library {
    fn refresh_conversation_thumbnails(
        &mut self,
        visible: HashSet<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        let thumbnails = &mut selection.conversation.thumbnails;
        if thumbnails.visible == visible {
            return;
        }
        thumbnails.images.retain(|token, image| {
            let keep = visible.contains(token);
            if !keep && let Some(image) = image.take() {
                let _ = window.drop_image(image);
            }
            keep
        });
        thumbnails.visible = visible;
        self.load_next_conversation_thumbnail(window, cx);
    }

    fn load_next_conversation_thumbnail(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        let thumbnails = &mut selection.conversation.thumbnails;
        if thumbnails.load.is_some() {
            return;
        }
        let Some(token) = thumbnails
            .visible
            .iter()
            .find(|token| !thumbnails.images.contains_key(*token))
            .cloned()
        else {
            return;
        };

        let project = selection.project.clone();
        let projects = self.projects_dir.clone();
        let worker = cx.background_executor().spawn(async move {
            let image = read_conversation_image(&projects, &project, &token)
                .and_then(|(kind, bytes)| asset_image::decode_thumbnail(bytes, kind, RASTER_SIDE))
                .ok();
            (token, image)
        });
        thumbnails.load = Some(cx.spawn_in(window, async move |library, cx| {
            let (token, image) = worker.await;
            let _ = library.update_in(cx, |library, window, cx| {
                let Some(selection) = &mut library.selection else {
                    return;
                };
                let thumbnails = &mut selection.conversation.thumbnails;
                thumbnails.load = None;
                if thumbnails.visible.contains(&token) {
                    thumbnails.images.insert(token, image);
                    cx.notify();
                }
                library.load_next_conversation_thumbnail(window, cx);
            });
        }));
    }
}
