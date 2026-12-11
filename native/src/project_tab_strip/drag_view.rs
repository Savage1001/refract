use super::{TAB_GAP, tab_frame};
use crate::{
    Palette,
    project_tabs::{ProjectTab, ProjectTabs},
    vertically_lifted_card::CardPosition,
    workspace_motion::layout_progress,
};
use gpui::{
    AnyElement, Context, DispatchPhase, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, ScrollHandle, Window, canvas, div, prelude::*, px, rgb, svg,
};
use gpui_component::WindowExt as _;
use std::time::{Duration, Instant};

const DRAG_THRESHOLD: Pixels = px(4.);

#[derive(Default)]
pub(crate) struct TabDrag {
    press: Option<TabPress>,
    landing: Option<TabLanding>,
}

struct TabPress {
    id: String,
    start_x: Pixels,
    grab_x: Pixels,
    drag_x: Option<Pixels>,
    scroll_frame: Option<Instant>,
}

struct TabLanding {
    id: String,
    from: Pixels,
    to: Pixels,
    width: Pixels,
    start: Instant,
}

struct DropSlot {
    from: usize,
    to: usize,
    width: Pixels,
    left: Pixels,
    original_left: Pixels,
    preview_left: Pixels,
}

impl DropSlot {
    fn at(tabs: &ProjectTabs, press: &TabPress, x: Pixels) -> Option<Self> {
        let from = tabs.projects.iter().position(|tab| tab.id == press.id)?;
        let scroll = &tabs.scroll;
        let source = scroll.bounds_for_item(from)?;
        let width = source.size.width;
        let offset = scroll.offset().x;
        let viewport = scroll.bounds();
        let unscrolled_left = x - press.grab_x - offset;
        let center = unscrolled_left + width / 2.;
        let to = (0..tabs.projects.len())
            .filter(|&index| index != from)
            .filter_map(|index| scroll.bounds_for_item(index))
            .take_while(|bounds| bounds.center().x < center)
            .count();
        let target = scroll.bounds_for_item(to)?;
        let left = if to > from {
            target.right() - width
        } else {
            target.left()
        };
        // Keep the entire preview in the visible portion of the tab bar.
        let min = viewport.left() - offset;
        let max = (viewport.right() - offset - width).max(min);
        Some(Self {
            from,
            to,
            width,
            left,
            original_left: source.left(),
            preview_left: unscrolled_left.clamp(min, max),
        })
    }

    fn shift(&self, index: usize) -> Pixels {
        if (self.to..self.from).contains(&index) {
            self.width + TAB_GAP
        } else if (self.from + 1..=self.to).contains(&index) {
            -(self.width + TAB_GAP)
        } else {
            px(0.)
        }
    }
}

pub(super) struct DragFrame {
    pub(super) lifted: usize,
    slot: Option<DropSlot>,
    preview_left: Pixels,
    width: Pixels,
}

impl DragFrame {
    pub(super) fn new(
        tabs: &ProjectTabs,
        window: &Window,
        cx: &Context<ProjectTabs>,
    ) -> Option<Self> {
        let scroll = &tabs.scroll;
        let origin = scroll.bounds().left() - scroll.offset().x;
        if let Some(press) = &tabs.tab_drag.press
            && tabs.active.as_deref() == Some(press.id.as_str())
            && tabs.can_switch()
            && let Some(x) = press.drag_x
            && let Some(slot) = DropSlot::at(tabs, press, x)
        {
            return Some(Self {
                lifted: slot.from,
                preview_left: slot.preview_left - origin,
                width: slot.width,
                slot: Some(slot),
            });
        }

        let landing = tabs.tab_drag.landing.as_ref()?;
        let now = cx.background_executor().now();
        let progress = layout_progress(landing.start, now)?;
        if cx.reduce_motion() || !window.is_visible() {
            return None;
        }
        let lifted = tabs.projects.iter().position(|tab| tab.id == landing.id)?;
        let x = landing.from + (landing.to - landing.from) * progress;
        window.request_animation_frame();
        Some(Self {
            lifted,
            slot: None,
            preview_left: x - origin,
            width: landing.width,
        })
    }

    pub(super) fn dragging(&self) -> bool {
        self.slot.is_some()
    }

    pub(super) fn slot(&self, scroll: &ScrollHandle, palette: Palette) -> Option<AnyElement> {
        let slot = self.slot.as_ref()?;
        Some(
            tab_frame()
                .debug_selector(|| "project-tab-drop-slot".into())
                .absolute()
                .bottom_0()
                .left(slot.left + scroll.offset().x - scroll.bounds().left())
                .w(slot.width)
                .border_1()
                .border_color(rgb(palette.accent).opacity(0.55))
                .bg(rgb(palette.accent).opacity(0.09))
                .into_any_element(),
        )
    }

    pub(super) fn preview(&self, tabs: &ProjectTabs, palette: Palette) -> impl IntoElement {
        let tab = &tabs.projects[self.lifted];
        tab_frame()
            .debug_selector(|| "project-tab-drag-preview".into())
            .absolute()
            .bottom_0()
            .left(self.preview_left)
            .w(self.width)
            .bg(rgb(palette.selection))
            .border_color(rgb(palette.accent))
            .shadow_md()
            .child(
                div()
                    .min_w(px(40.))
                    .px(px(8.))
                    .flex_1()
                    .truncate()
                    .child(tab.name.clone()),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(26.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        svg()
                            .path("refract/close.svg")
                            .size(px(14.))
                            .text_color(rgb(palette.sidebar_muted)),
                    ),
            )
    }
}

pub(super) fn tab_shift(
    tab: &ProjectTab,
    drag: Option<&DragFrame>,
    index: usize,
    now: Instant,
    animate: bool,
    window: &Window,
) -> Pixels {
    let target = drag
        .and_then(|drag| drag.slot.as_ref())
        .map_or(px(0.), |slot| slot.shift(index));
    let previous = tab.drag_shift.get();
    if previous.is_none() && target == px(0.) {
        return target;
    }
    let from_rest = CardPosition {
        target: px(0.),
        from: px(0.),
        start: now,
    };
    let position = CardPosition::retarget(previous.or(Some(from_rest)), target, now, animate);
    let offset = position.offset(now);
    if offset != px(0.) {
        window.request_animation_frame();
    }
    tab.drag_shift
        .set((target != px(0.) || offset != px(0.)).then_some(position));
    target + offset
}

impl ProjectTabs {
    pub(super) fn press_project_tab(
        &mut self,
        id: &str,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.activate_from_pointer(Some(id.to_owned()), window, cx);
        // Activation sets focus itself, including a restored editor or find
        // field. The tab's default mouse-down focus would overwrite it.
        window.prevent_default();
        if self.active.as_deref() != Some(id) || !self.can_switch() || window.has_active_dialog(cx)
        {
            return;
        }
        self.tab_drag.landing = None;
        self.tab_drag.press = self
            .projects
            .iter()
            .position(|tab| tab.id == id)
            .filter(|_| self.projects.len() > 1)
            .and_then(|index| self.scroll.bounds_for_item(index))
            .map(|bounds| TabPress {
                id: id.to_owned(),
                start_x: event.position.x,
                grab_x: event.position.x - bounds.left() - self.scroll.offset().x,
                drag_x: None,
                scroll_frame: None,
            });
    }

    pub(crate) fn scroll_tab_drag(&mut self, window: &Window, cx: &Context<Self>) {
        let Some(press) = &mut self.tab_drag.press else {
            return;
        };
        let Some(x) = press.drag_x else {
            return;
        };
        let viewport = self.scroll.bounds();
        let edge = px(24.).min(viewport.size.width / 3.);
        if edge == px(0.) {
            return;
        }
        let left = ((viewport.left() + edge - x) / edge).clamp(0., 1.);
        let right = ((x - viewport.right() + edge) / edge).clamp(0., 1.);
        let offset = self.scroll.offset();
        let min = -self.scroll.max_offset().x;
        let direction = left - right;
        if (direction > 0. && offset.x < px(0.)) || (direction < 0. && offset.x > min) {
            let now = cx.background_executor().now();
            let elapsed = press
                .scroll_frame
                .replace(now)
                .map_or(Duration::ZERO, |previous| {
                    now.saturating_duration_since(previous)
                        .min(Duration::from_millis(32))
                });
            let delta = px(480.) * (elapsed.as_secs_f32() * direction);
            self.scroll
                .set_offset(gpui::point((offset.x + delta).clamp(min, px(0.)), offset.y));
            window.request_animation_frame();
        } else {
            press.scroll_frame = None;
        }
    }

    pub(crate) fn cancel_tab_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let dragging = self
            .tab_drag
            .press
            .as_ref()
            .is_some_and(|press| press.drag_x.is_some());
        self.finish_tab_drag(None, window, cx);
        dragging
    }

    fn move_tab_drag(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(press) = &mut self.tab_drag.press else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.cancel_tab_drag(window, cx);
            return;
        }
        let x = event.position.x;
        if press.drag_x != Some(x)
            && (press.drag_x.is_some() || (x - press.start_x).abs() >= DRAG_THRESHOLD)
        {
            press.drag_x = Some(x);
            cx.notify();
        }
    }

    fn finish_tab_drag(
        &mut self,
        release_x: Option<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(press) = self.tab_drag.press.take() else {
            return;
        };
        let Some(last_x) = press.drag_x else {
            return;
        };
        let now = cx.background_executor().now();
        let slot = DropSlot::at(self, &press, release_x.unwrap_or(last_x));
        if let Some(slot) = slot {
            let reordering = slot.from != slot.to
                && release_x.is_some()
                && self.can_switch()
                && self.active.as_deref() == Some(press.id.as_str())
                && !window.has_active_dialog(cx);
            if reordering {
                // The new layout already includes the slot's shifts. Carry
                // any unfinished movement into that layout on release.
                for (index, tab) in self.projects.iter().enumerate() {
                    let from = tab
                        .drag_shift
                        .get()
                        .map_or(px(0.), |position| position.target + position.offset(now))
                        - slot.shift(index);
                    tab.drag_shift.set((from != px(0.)).then_some(CardPosition {
                        target: px(0.),
                        from,
                        start: now,
                    }));
                }
                let tab = self.projects.remove(slot.from);
                self.projects.insert(slot.to, tab);
                self.persist_startup_tabs(cx);
            }
            let to = if reordering {
                slot.left
            } else {
                slot.original_left
            };
            if !cx.reduce_motion() && slot.preview_left != to {
                self.tab_drag.landing = Some(TabLanding {
                    id: press.id,
                    from: slot.preview_left,
                    to,
                    width: slot.width,
                    start: now,
                });
            }
        }
        cx.notify();
    }
}

// Use window capture so a vertical pointer excursion still delivers moves and
// the release. Only the tab label can arm this listener.
pub(super) fn drag_events(cx: &Context<ProjectTabs>) -> impl IntoElement {
    let tabs = cx.weak_entity();
    canvas(
        |_, _, _| (),
        move |_, (), window, _| {
            let moving_tabs = tabs.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, app| {
                if phase == DispatchPhase::Capture
                    && let Some(tabs) = moving_tabs.upgrade()
                    && tabs.read(app).tab_drag.press.is_some()
                {
                    tabs.update(app, |tabs, cx| tabs.move_tab_drag(event, window, cx));
                }
            });
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, app| {
                if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                    let _ = tabs.update(app, |tabs, cx| {
                        tabs.finish_tab_drag(Some(event.position.x), window, cx);
                    });
                }
            });
        },
    )
    .absolute()
    .size_full()
}
