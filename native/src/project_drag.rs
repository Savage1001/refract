use super::Palette;
use gpui::{
    AnyElement, Bounds, Context, FontWeight, ObjectFit, Pixels, Point, Render, RenderImage, Size,
    Window, div, img, point, prelude::*, px, rgb,
};
use refract_native::Project;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::Instant,
};

const WIDTH: f32 = 180.;
const HEIGHT: f32 = 88.;
const PICKUP_SECONDS: f32 = 0.19;
const LANDING_SECONDS: f32 = 0.24;

pub(super) struct ProjectDrag {
    pub(super) id: String,
    card: DragCard,
    pickup: RefCell<Option<Rc<Pickup>>>,
}

impl ProjectDrag {
    pub(super) fn new(
        project: &Project,
        thumbnail: Option<Arc<RenderImage>>,
        palette: Palette,
    ) -> Self {
        Self {
            id: project.id.clone(),
            card: DragCard {
                name: project.name.clone(),
                thumbnail,
                palette,
            },
            pickup: RefCell::default(),
        }
    }

    pub(super) fn lift(
        &self,
        offset: Point<Pixels>,
        now: Instant,
        animate: bool,
    ) -> ProjectDragView {
        let pickup = Rc::new(Pickup {
            start: now,
            offset,
            animate: Cell::new(animate),
            rendered_at: Cell::new(now),
        });
        self.pickup.replace(Some(pickup.clone()));
        ProjectDragView {
            card: self.card.clone(),
            pickup,
            lift: Rc::new(ProjectLift {
                id: self.id.clone(),
                hover: RefCell::default(),
            }),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum ProjectDropTarget {
    Library,
    Folder(String),
}

#[derive(Clone)]
pub(super) struct ProjectDropPreview {
    pub(super) id: String,
    pub(super) target: ProjectDropTarget,
}

pub(super) struct ProjectLift {
    pub(super) id: String,
    pub(super) hover: RefCell<Option<ProjectHover>>,
}

pub(super) struct ProjectHover {
    pub(super) pointer: Point<Pixels>,
    pub(super) scroll: Point<Pixels>,
    pub(super) entry: Point<Pixels>,
    pub(super) target: Option<ProjectDropTarget>,
}

#[derive(Clone)]
struct DragCard {
    name: String,
    thumbnail: Option<Arc<RenderImage>>,
    palette: Palette,
}

impl DragCard {
    fn render(&self, origin: Point<Pixels>, scale: f32, opacity: f32) -> impl IntoElement {
        let palette = self.palette;
        div()
            .debug_selector(|| "project-drag-card".into())
            .absolute()
            .left(origin.x)
            .top(origin.y)
            .w(px(WIDTH * scale))
            .h(px(HEIGHT * scale))
            .flex()
            .items_center()
            .gap(px(10. * scale))
            .p(px(10. * scale))
            .rounded(px(10. * scale))
            .border_1()
            .border_color(rgb(palette.input_border))
            .bg(rgb(palette.surface))
            .text_color(rgb(palette.text))
            .shadow_md()
            .opacity(opacity)
            .overflow_hidden()
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(48. * scale))
                    .h(px(66. * scale))
                    .rounded(px(4. * scale))
                    .border_1()
                    .border_color(rgb(palette.border))
                    .overflow_hidden()
                    .when_some(self.thumbnail.clone(), |page, thumbnail| {
                        page.bg(rgb(0xffffff))
                            .child(img(thumbnail).size_full().object_fit(ObjectFit::Contain))
                    })
                    .when(self.thumbnail.is_none(), |page| {
                        page.bg(rgb(palette.canvas))
                            .text_color(rgb(palette.muted))
                            .text_size(px(10. * scale))
                            .child("TEX")
                    }),
            )
            .child(
                div()
                    .min_w(px(0.))
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(13. * scale))
                    .child(self.name.clone()),
            )
    }
}

struct Pickup {
    start: Instant,
    offset: Point<Pixels>,
    animate: Cell<bool>,
    rendered_at: Cell<Instant>,
}

impl Pickup {
    fn frame(
        &self,
        now: Instant,
        cursor: Point<Pixels>,
        viewport: Size<Pixels>,
    ) -> (Point<Pixels>, f32, f32, bool) {
        let t = if self.animate.get() {
            progress(self.start, now, PICKUP_SECONDS)
        } else {
            1.
        };
        let eased = ease_out(t);
        let attached = point(px(10.), px(10.));
        let scale = 0.73 + 0.27 * eased;
        let origin = cursor + attached * eased;
        let visible_origin = point(
            origin
                .x
                .clamp(px(0.), (viewport.width - px(WIDTH * scale)).max(px(0.))),
            origin
                .y
                .clamp(px(0.), (viewport.height - px(HEIGHT * scale)).max(px(0.))),
        );
        (visible_origin - cursor, scale, 0.4 + 0.6 * eased, t < 1.)
    }
}

pub(super) struct ProjectDragView {
    pub(super) lift: Rc<ProjectLift>,
    card: DragCard,
    pickup: Rc<Pickup>,
}

impl Render for ProjectDragView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if cx.reduce_motion() || !window.is_visible() {
            self.pickup.animate.set(false);
        }
        let now = cx.background_executor().now();
        self.pickup.rendered_at.set(now);
        let (origin, scale, opacity, moving) =
            self.pickup
                .frame(now, window.mouse_position(), window.viewport_size());
        if moving {
            window.request_animation_frame();
        }
        // GPUI paints the drag view at the cursor minus the original grab offset.
        div().relative().child(
            self.card
                .render(self.pickup.offset + origin, scale, opacity),
        )
    }
}

pub(super) struct ProjectLanding {
    card: DragCard,
    start: Instant,
    from: Point<Pixels>,
    pub(super) preview: ProjectDropPreview,
    release: Point<Pixels>,
    scale: f32,
    opacity: f32,
}

impl ProjectLanding {
    pub(super) fn new(
        drag: &ProjectDrag,
        window: &Window,
        target: ProjectDropTarget,
        now: Instant,
    ) -> Option<Self> {
        let cursor = window.mouse_position();
        let pickup = drag.pickup.borrow();
        let pickup = pickup.as_ref()?;
        // Mouse-up can arrive between frames. Start from the last painted scale and opacity.
        let (offset, scale, opacity, _) =
            pickup.frame(pickup.rendered_at.get(), cursor, window.viewport_size());
        Some(Self {
            card: drag.card.clone(),
            start: now,
            from: cursor + offset,
            preview: ProjectDropPreview {
                id: drag.id.clone(),
                target,
            },
            release: cursor,
            scale,
            opacity,
        })
    }

    pub(super) fn finished(&self, now: Instant) -> bool {
        progress(self.start, now, LANDING_SECONDS) >= 1.
    }

    pub(super) fn reveal(&self, now: Instant) -> f32 {
        let t = progress(self.start, now, LANDING_SECONDS);
        ((t - 0.35) / 0.65).clamp(0., 1.)
    }

    pub(super) fn render(
        &self,
        window: &Window,
        now: Instant,
        slot: Option<Bounds<Pixels>>,
    ) -> AnyElement {
        let t = progress(self.start, now, LANDING_SECONDS);
        window.request_animation_frame();
        let eased = ease_out(t);
        let scale = self.scale * (1. - 0.78 * eased);
        let half_size = point(px(WIDTH * 0.5), px(HEIGHT * 0.5));
        let center = self.from + half_size * self.scale;
        let target = slot.map_or(self.release, |bounds| bounds.center());
        let origin = center + (target - center) * eased - half_size * scale;
        let opacity = self.opacity * (1. - t * t);
        self.card.render(origin, scale, opacity).into_any_element()
    }
}

fn progress(start: Instant, now: Instant, seconds: f32) -> f32 {
    (now.saturating_duration_since(start).as_secs_f32() / seconds).min(1.)
}

fn ease_out(t: f32) -> f32 {
    1. - (1. - t).powi(3)
}
