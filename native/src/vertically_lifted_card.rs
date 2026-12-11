use gpui::ScrollHandle;
use gpui::{
    AnyElement, App, Bounds, Element, GlobalElementId, InspectorElementId, LayoutId, Pixels,
    Window, point, px,
};
use std::{cell::Cell, rc::Rc, time::Instant};

// Keep the card's layout slot and paint the actual card above its siblings.
pub(super) struct VerticallyLiftedCard {
    pub(super) card: Option<AnyElement>,
    pub(super) grab_y: Pixels,
    pub(super) clip: bool,
}

impl Element for VerticallyLiftedCard {
    type RequestLayoutState = ();
    type PrepaintState = ();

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
        (self.card.as_mut().unwrap().request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        _: &mut App,
    ) {
        let mask = self.clip.then(|| window.content_mask());
        let top = window.mouse_position().y - self.grab_y;
        let top = mask.map_or(top, |mask| {
            let min = mask.bounds.top();
            let max = (mask.bounds.bottom() - bounds.size.height).max(min);
            top.clamp(min, max)
        });
        window.defer_draw(
            self.card.take().unwrap(),
            window.element_offset() + point(px(0.), top - bounds.top()),
            0,
            mask,
        );
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }
}

#[derive(Clone, Copy)]
pub(super) struct CardPosition {
    pub(super) target: Pixels,
    pub(super) from: Pixels,
    pub(super) start: Instant,
}

impl CardPosition {
    pub(super) fn offset(self, now: Instant) -> Pixels {
        let progress = super::workspace_motion::layout_progress(self.start, now).unwrap_or(1.);
        (self.from - self.target) * (1. - progress)
    }

    pub(super) fn retarget(
        previous: Option<Self>,
        target: Pixels,
        now: Instant,
        animate: bool,
    ) -> Self {
        match previous {
            Some(previous) if animate && previous.target == target => previous,
            Some(previous) if animate => Self {
                target,
                from: previous.target + previous.offset(now),
                start: now,
            },
            _ => Self {
                target,
                from: target,
                start: now,
            },
        }
    }
}

pub(super) struct SlidingCard {
    pub(super) card: gpui::AnyElement,
    pub(super) position: Rc<Cell<Option<CardPosition>>>,
    pub(super) held_top: Option<Pixels>,
    pub(super) scroll: ScrollHandle,
    pub(super) animate: bool,
}

impl gpui::Element for SlidingCard {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> (gpui::LayoutId, ()) {
        (self.card.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut gpui::App,
    ) {
        let now = cx.background_executor().now();
        let target = bounds.top() - self.scroll.offset().y;
        if let Some(top) = self.held_top.filter(|_| self.animate) {
            window.with_element_offset(point(px(0.), top - target), |window| {
                self.card.prepaint(window, cx);
            });
            return;
        }
        let position = CardPosition::retarget(self.position.get(), target, now, self.animate);
        self.position.set(Some(position));
        let offset = position.offset(now);
        if offset != px(0.) {
            window.request_animation_frame();
        }
        window.with_element_offset(point(px(0.), offset), |window| {
            self.card.prepaint(window, cx);
        });
    }

    fn paint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut gpui::App,
    ) {
        self.card.paint(window, cx);
    }
}
