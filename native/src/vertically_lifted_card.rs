use gpui::{
    AnyElement, App, Bounds, Element, GlobalElementId, InspectorElementId, LayoutId, Pixels,
    Window, point, px,
};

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
