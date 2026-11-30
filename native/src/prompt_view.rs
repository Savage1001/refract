use crate::Palette;
use gpui::{
    App, BoxShadow, FocusHandle, FontWeight, SharedString, TestSupportExt as _, Window, div, point,
    prelude::*, px, rgb,
};
use gpui_component::{WindowExt, dialog::DialogTitle};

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
        dialog
            .width(width)
            .centered()
            .min_h(px(0.))
            .p_0()
            .rounded(px(12.))
            .bg(rgb(palette.surface))
            .border_color(rgb(palette.input_border))
            .close_button(false)
            .overlay_closable(false)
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
                                let sender = sender.clone();
                                prompt_button("prompt-cancel", label, focus, palette, false)
                                    .on_click(move |_, window, app| {
                                        let _ = sender.try_send(false);
                                        window.close_dialog(app);
                                    })
                            }))
                            .child(
                                prompt_button(
                                    "prompt-confirm",
                                    action,
                                    &confirm_focus,
                                    palette,
                                    true,
                                )
                                .on_click({
                                    let sender = sender.clone();
                                    move |_, window, app| {
                                        let _ = sender.try_send(true);
                                        window.close_dialog(app);
                                    }
                                }),
                            ),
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
) -> gpui::Stateful<gpui::Div> {
    let (background, border, hover) = if primary {
        (palette.accent, palette.accent, palette.accent_hover)
    } else {
        (palette.surface, palette.input_border, palette.hover)
    };
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label)
        .debug_selector(|| id.into())
        .track_focus(focus)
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
}
