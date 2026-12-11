use crate::Palette;
use gpui::{
    App, BoxShadow, FocusHandle, FontWeight, SharedString, Window, div, point, prelude::*, px, rgb,
};
use gpui_component::{
    WindowExt,
    dialog::{DialogEntrance, DialogTitle},
};

pub(super) fn open(
    window: &mut Window,
    cx: &mut App,
    title: impl Into<SharedString>,
    detail: Option<&str>,
    action: &'static str,
    cancel: Option<&'static str>,
) -> async_channel::Receiver<bool> {
    let title = title.into();
    let detail = detail.map(SharedString::from);
    let confirm_focus = cx.focus_handle().tab_stop(true);
    let cancel_focus = cancel.map(|_| cx.focus_handle().tab_stop(true));
    let initial_focus = cancel_focus.as_ref().unwrap_or(&confirm_focus).clone();
    let (sender, answer) = async_channel::bounded(1);
    window.open_dialog(cx, move |dialog, window, app| {
        let palette = Palette::for_theme(app);
        let width = (window.viewport_size().width - px(32.)).clamp(px(0.), px(440.));
        let dismissed = sender.clone();
        let keyboard_answer = sender.clone();
        let keyboard_confirm = confirm_focus.clone();
        dialog
            .width(width)
            .centered()
            .entrance(DialogEntrance::Fade)
            .min_h(px(0.))
            .p_0()
            .rounded(px(12.))
            .bg(rgb(palette.surface))
            .border_color(rgb(palette.input_border))
            .close_button(false)
            .on_ok(move |_, window, app| {
                let _ = keyboard_answer.try_send(keyboard_confirm.is_focused(window));
                window.close_dialog(app);
                false
            })
            .child(
                div()
                    .p(px(28.))
                    .text_color(rgb(palette.text))
                    .child(
                        DialogTitle::new().child(
                            div()
                                .text_size(px(18.))
                                .line_height(px(27.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(title.clone()),
                        ),
                    )
                    .children(detail.clone().map(|detail| {
                        div()
                            .mt(px(24.))
                            .text_size(px(13.))
                            .line_height(px(19.5))
                            .child(detail)
                    }))
                    .child(
                        div()
                            .mt(px(24.))
                            .pt(px(16.))
                            .border_t_1()
                            .border_color(rgb(palette.border))
                            .flex()
                            .flex_wrap()
                            .justify_end()
                            .gap(px(6.))
                            .children(cancel.zip(cancel_focus.as_ref()).map(|(label, focus)| {
                                prompt_button(
                                    "prompt-cancel",
                                    label,
                                    focus,
                                    palette,
                                    false,
                                    sender.clone(),
                                )
                            }))
                            .child(prompt_button(
                                "prompt-confirm",
                                action,
                                &confirm_focus,
                                palette,
                                true,
                                sender.clone(),
                            )),
                    ),
            )
            .on_close(move |_, _, _| {
                let _ = dismissed.try_send(false);
            })
    });
    window.focus(&initial_focus, cx);
    answer
}

fn prompt_button(
    id: &'static str,
    label: &'static str,
    focus: &FocusHandle,
    palette: Palette,
    primary: bool,
    sender: async_channel::Sender<bool>,
) -> gpui::Stateful<gpui::Div> {
    let (background, border, hover) = if primary {
        (palette.accent, palette.accent, palette.accent_hover)
    } else {
        (palette.surface, palette.input_border, palette.hover)
    };
    let respond = move |window: &mut Window, app: &mut App| {
        let _ = sender.try_send(primary);
        window.close_dialog(app);
    };
    let respond_to_key = respond.clone();
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label)
        .debug_selector(|| id.into())
        .track_focus(focus)
        .on_click(move |_, window, app| respond(window, app))
        .on_key_down(move |event, window, app| {
            if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                window.prevent_default();
                app.stop_propagation();
                respond_to_key(window, app);
            }
        })
        .cursor_pointer()
        .min_w(px(76.))
        .px(px(12.))
        .py(px(8.))
        .rounded(px(6.))
        .border_1()
        .text_center()
        .text_size(px(12.))
        .line_height(px(18.))
        .when(primary, |button| {
            button
                .text_color(rgb(0xffffff))
                .font_weight(FontWeight::SEMIBOLD)
        })
        .bg(rgb(background))
        .border_color(rgb(border))
        .hover(move |style| style.bg(rgb(hover)))
        .focus_visible(move |style| {
            style.shadow(vec![
                BoxShadow {
                    color: rgb(palette.accent).into(),
                    offset: point(px(0.), px(0.)),
                    blur_radius: px(0.),
                    spread_radius: px(4.),
                    inset: false,
                },
                BoxShadow {
                    color: rgb(palette.surface).into(),
                    offset: point(px(0.), px(0.)),
                    blur_radius: px(0.),
                    spread_radius: px(2.),
                    inset: false,
                },
            ])
        })
        .child(label)
}

#[cfg(all(test, feature = "ui-tests"))]
pub(super) fn answer(cx: &mut gpui::VisualTestContext, accepted: bool) {
    cx.update(|window, app| assert!(window.has_active_dialog(app)));
    cx.refresh().unwrap();
    if accepted {
        let button = cx
            .debug_bounds("prompt-confirm")
            .expect("prompt action is visible");
        cx.simulate_click(button.center(), gpui::Modifiers::none());
    } else {
        cx.simulate_keystrokes("enter");
    }
    cx.update(|window, app| assert!(!window.has_active_dialog(app)));
    cx.refresh().unwrap();
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use gpui::{Context, Render, TestAppContext};
    use gpui_component::Root;
    use std::time::Duration;

    struct EmptyView;

    impl Render for EmptyView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    /// Like Settings, the prompt should fade in at its resting position
    /// instead of sliding down from the top as the default dialog entrance
    /// does.
    #[gpui::test]
    fn prompt_enters_at_its_resting_position(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        cx.update(|app| app.set_reduce_motion(false));
        let (_, cx) = cx.add_window_view(|window, cx| Root::new(cx.new(|_| EmptyView), window, cx));
        cx.simulate_resize(gpui::size(px(1024.), px(768.)));
        cx.update(|window, app| {
            let _answer = open(
                window,
                app,
                "Move Paper to Deleted projects?",
                None,
                "Delete project",
                Some("Cancel"),
            );
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        // Part-way through the entrance the surface is already mounted but
        // still travelling under the default slide-down entrance.
        cx.executor().advance_clock(Duration::from_millis(40));
        cx.refresh().unwrap();
        let entering = cx
            .debug_bounds("dialog-0")
            .expect("prompt surface is painted during its entrance");

        cx.executor().advance_clock(Duration::from_secs(1));
        cx.refresh().unwrap();
        let resting = cx
            .debug_bounds("dialog-0")
            .expect("prompt surface stays painted after its entrance");

        assert_eq!(
            entering, resting,
            "the prompt should fade in place like Settings, not drop in from the top"
        );
    }
}
