use super::{asset_image, tracked_label};
use gpui::{FocusHandle, FontWeight, RenderImage, SharedString, div, prelude::*, px};
use gpui_component::button::{Button, ButtonVariants as _};
use std::sync::{Arc, LazyLock};

pub(super) static REFRACT_LOGO: LazyLock<Arc<RenderImage>> = LazyLock::new(|| {
    asset_image::decode(
        include_bytes!("../../resources/logo.png").to_vec(),
        refract_native::file_preview::ImageKind::Png,
    )
    .expect("the bundled Refract logo is a valid PNG")
});

pub(super) fn grab_cursor() -> gpui::CursorStyle {
    // GPUI's Windows backend falls back to the arrow for OpenHand.
    if cfg!(windows) {
        gpui::CursorStyle::PointingHand
    } else {
        gpui::CursorStyle::OpenHand
    }
}

pub(super) fn monospace_font() -> &'static str {
    if cfg!(target_os = "windows") {
        "Consolas"
    } else if cfg!(target_os = "macos") {
        "Menlo"
    } else {
        "Liberation Mono"
    }
}

pub(super) fn dialog_form_footer(
    focus: &FocusHandle,
    action: impl Into<SharedString>,
) -> impl gpui::IntoElement {
    use gpui_component::dialog::{Confirm, DialogClose, DialogFooter};

    let focus = focus.clone();
    DialogFooter::new()
        .child(
            div().child(
                DialogClose::new().trigger(|button| button.label("Cancel").cursor_pointer()),
            ),
        )
        .child(
            Button::new("confirm")
                .cursor_pointer()
                .primary()
                .label(action)
                .track_focus(&focus)
                .on_click(move |_, window, cx| {
                    focus.dispatch_action(&Confirm { secondary: false }, window, cx);
                }),
        )
}

pub(super) fn dialog_title(text: impl Into<SharedString>) -> impl gpui::IntoElement {
    div()
        .text_size(px(18.))
        .line_height(px(27.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(tracked_label::tracked_label(text, -0.025))
}

pub(super) fn tool_heading(text: &'static str) -> impl gpui::IntoElement {
    div()
        .text_size(px(18.))
        .line_height(px(27.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(tracked_label::tracked_label(text, -0.02))
}
