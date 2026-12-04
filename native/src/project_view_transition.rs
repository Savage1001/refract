use gpui::{
    AnyElement, App, Bounds, Div, Element, GlobalElementId, Hsla, InspectorElementId,
    IntoElement as _, LayoutId, Pixels, Point, ScrollHandle, Styled as _, Window, px, quad,
    relative,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::Instant,
};

use super::{
    PROJECT_ACTIONS_GAP, PROJECT_DATE_WIDTH, project_management_view::PROJECT_ACTIONS_SIZE,
};

#[derive(Clone, Eq, Hash, PartialEq)]
pub(super) enum CardKey {
    Project(String),
    Folder(String),
}

#[derive(Default)]
pub(super) struct ProjectCardBounds {
    pub(super) measured: RefCell<HashMap<CardKey, Bounds<Pixels>>>,
    pub(super) rendered_mix: Cell<f32>,
    folder_offset: Cell<Point<Pixels>>,
}

#[derive(Clone, Copy)]
pub(super) struct ProjectViewSlide {
    pub(super) start: Instant,
    pub(super) highlight_from: f32,
    pub(super) cards_from: f32,
    pub(super) grid: bool,
}

impl ProjectViewSlide {
    pub(super) fn target(self) -> f32 {
        if self.grid { 1. } else { 0. }
    }

    pub(super) fn cards_fraction(self, now: Instant) -> f32 {
        let duration = super::workspace_motion::LAYOUT_DURATION;
        let elapsed = now.saturating_duration_since(self.start).min(duration);
        let elapsed = elapsed.as_secs_f32() / duration.as_secs_f32();
        self.cards_from + (self.target() - self.cards_from) * elapsed
    }
}

#[derive(Clone, Copy)]
pub(super) struct ProjectCardMorph {
    pub(super) horizontal: f32,
    pub(super) vertical: f32,
}

impl ProjectCardMorph {
    fn at(grid_mix: f32) -> Self {
        // Make columns before stacking cards into grid rows. Reverse that order for List.
        let ease = |value: f32| {
            let value = value.clamp(0., 1.);
            value * value * (3. - 2. * value)
        };
        Self {
            horizontal: ease(grid_mix * 2.),
            vertical: ease(grid_mix * 2. - 1.),
        }
    }

    pub(super) fn between(from: f32, mix: f32, to: f32) -> (Self, Self) {
        let start = Self::at(from);
        let current = Self::at(mix);
        let end = Self::at(to);
        let proportion = |from, current, to| {
            if from == to {
                1.
            } else {
                (current - from) / (to - from)
            }
        };
        (
            Self {
                horizontal: proportion(start.horizontal, current.horizontal, end.horizontal),
                vertical: proportion(start.vertical, current.vertical, end.vertical),
            },
            current,
        )
    }

    pub(super) fn date_width(self) -> Pixels {
        px(PROJECT_DATE_WIDTH + (76. - PROJECT_DATE_WIDTH) * self.horizontal)
    }
}

pub(super) struct ProjectCardContent {
    morph: ProjectCardMorph,
    right_padding: Pixels,
    footer_width: Pixels,
}

impl ProjectCardContent {
    pub(super) fn new(morph: ProjectCardMorph, show_date: bool, in_folder: bool) -> Self {
        let list_right = if in_folder { 13. } else { 14. };
        let mut footer_width = px(PROJECT_ACTIONS_SIZE);
        if show_date {
            footer_width += morph.date_width() + px(PROJECT_ACTIONS_GAP);
        }
        Self {
            morph,
            right_padding: px(list_right + (20. - list_right) * morph.vertical),
            footer_width,
        }
    }

    pub(super) fn body(&self, body: Div, icon_height: f32) -> Div {
        let vertical = self.morph.vertical;
        body.absolute()
            .left(px(14. + 6. * vertical))
            .right(self.right_padding + (self.footer_width + px(16.)) * (1. - vertical))
            .top(relative(0.5 * (1. - vertical)))
            .mt(px(20. * vertical - icon_height / 2. * (1. - vertical)))
            .bottom(relative(0.5 * (1. - vertical)))
            .mb(px(72. * vertical - icon_height / 2. * (1. - vertical)))
            .gap(px(14. + 2. * vertical))
            .overflow_hidden()
    }

    pub(super) fn footer(&self, footer: Div) -> Div {
        // Drop the footer below the title before spreading its controls across the box.
        let down = (self.morph.vertical * 2.).min(1.);
        footer
            .absolute()
            .left(px(14. + 6. * self.morph.vertical))
            .right(self.right_padding)
            .top(relative(0.5 + 0.5 * down))
            .mt(px(
                -PROJECT_ACTIONS_SIZE / 2. * (1. - down) - (20. + PROJECT_ACTIONS_SIZE) * down
            ))
            .h(px(PROJECT_ACTIONS_SIZE))
            .gap(px(0.))
    }

    pub(super) fn footer_spread(&self) -> f32 {
        (self.morph.vertical * 2. - 1.).max(0.)
    }
}

pub(super) enum MovingCard {
    Project(AnyElement),
    Folder { background: Hsla, border: Hsla },
    FolderLanding,
}

// Preserve destination layout slots while painting each card at its current bounds.
pub(super) struct TransitioningCard {
    pub(super) key: CardKey,
    pub(super) card: AnyElement,
    pub(super) motion: Option<(ProjectCardMorph, Bounds<Pixels>, MovingCard)>,
    pub(super) geometry: Rc<ProjectCardBounds>,
    pub(super) scroll: ScrollHandle,
}

impl Element for TransitioningCard {
    type RequestLayoutState = ();
    type PrepaintState = Bounds<Pixels>;

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.card.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        mut bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Bounds<Pixels> {
        let scroll = self.scroll.offset();
        if let Some((progress, from, moving)) = &mut self.motion {
            let inherited = self.geometry.folder_offset.get();
            // An ancestor may already be displaced, but every card interpolates to its own layout.
            let layout_origin = bounds.origin;
            bounds.origin -= inherited;
            let from_origin = from.origin + scroll;
            bounds.origin.x =
                from_origin.x + (bounds.origin.x - from_origin.x) * progress.horizontal;
            bounds.origin.y = from_origin.y + (bounds.origin.y - from_origin.y) * progress.vertical;
            bounds.size.width =
                from.size.width + (bounds.size.width - from.size.width) * progress.horizontal;
            bounds.size.height =
                from.size.height + (bounds.size.height - from.size.height) * progress.vertical;
            match moving {
                MovingCard::Project(card) => {
                    card.prepaint_as_root(bounds.origin, bounds.size.map(Into::into), window, cx);
                }
                MovingCard::FolderLanding => {
                    // The target body can still be opening. Paint the held folder
                    // above that clip while its destination slot reserves space.
                    let offset = bounds.origin - layout_origin;
                    let card = std::mem::replace(&mut self.card, gpui::div().into_any_element());
                    window.defer_draw(card, window.element_offset() + offset, 1, None);
                }
                MovingCard::Folder { .. } => {
                    let offset = bounds.origin - layout_origin;
                    self.geometry.folder_offset.set(inherited + offset);
                    window.with_element_offset(offset, |window| self.card.prepaint(window, cx));
                    self.geometry.folder_offset.set(inherited);
                }
            }
        } else {
            self.card.prepaint(window, cx);
        }
        let mut measured = bounds;
        measured.origin -= scroll;
        self.geometry
            .measured
            .borrow_mut()
            .insert(self.key.clone(), measured);
        bounds
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        bounds: &mut Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        match &mut self.motion {
            Some((_, _, MovingCard::Project(card))) => card.paint(window, cx),
            Some((_, _, MovingCard::Folder { background, border })) => {
                window.paint_quad(quad(
                    *bounds,
                    px(8.),
                    *background,
                    px(1.),
                    *border,
                    Default::default(),
                ));
                self.card.paint(window, cx);
            }
            Some((_, _, MovingCard::FolderLanding)) => {}
            None => self.card.paint(window, cx),
        }
    }
}
