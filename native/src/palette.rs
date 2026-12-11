use gpui::{App, px, rgb};
use gpui_component::{
    Theme, ThemeMode,
    scroll::{Scrollbar, ScrollbarHandle, ScrollbarMode},
};

#[derive(Clone, Copy)]
pub(super) struct Palette {
    pub(super) canvas: u32,
    pub(super) library: u32,
    pub(super) sidebar: u32,
    pub(super) surface: u32,
    pub(super) text: u32,
    pub(super) muted: u32,
    pub(super) sidebar_muted: u32,
    pub(super) border: u32,
    pub(super) input_border: u32,
    pub(super) form_border: u32,
    pub(super) hover: u32,
    pub(super) selection: u32,
    pub(super) message: u32,
    pub(super) accent: u32,
    pub(super) accent_hover: u32,
    pub(super) focus: u32,
    pub(super) shadow: u32,
    pub(super) error: u32,
    pub(super) error_surface: u32,
    pub(super) warning: u32,
    pub(super) warning_surface: u32,
    pub(super) success: u32,
    pub(super) success_surface: u32,
}

pub(super) fn project_tile_height(grid: bool) -> gpui::Pixels {
    px(if grid { 170. } else { 85. })
}

pub(super) const DESKTOP_SCROLLBAR_WIDTH: gpui::Pixels = px(10.);

pub(super) fn desktop_scrollbar(
    handle: &(impl ScrollbarHandle + Clone),
    palette: Palette,
) -> Scrollbar {
    Scrollbar::new(handle)
        .mode(ScrollbarMode::Always)
        .styles(|styles| {
            styles
                .track(|track| {
                    track
                        .width(DESKTOP_SCROLLBAR_WIDTH)
                        .bg(gpui::transparent_black())
                })
                .thumb(|thumb| {
                    thumb
                        .bg(rgb(palette.input_border))
                        .width(px(6.))
                        .inset(px(2.))
                        .radius(px(3.))
                })
        })
}

impl Palette {
    pub(super) fn for_theme(cx: &App) -> Self {
        match Theme::global(cx).mode {
            ThemeMode::Dark => Self {
                canvas: 0x0a0a0a,
                library: 0x000000,
                sidebar: 0x000000,
                surface: 0x111111,
                text: 0xf5f5f5,
                muted: 0x818181,
                sidebar_muted: 0xa3a3a3,
                border: 0x191919,
                input_border: 0x1e1e1e,
                form_border: 0x646464,
                hover: 0x141414,
                selection: 0x1a1b1b,
                message: 0x141414,
                accent: 0x346bf1,
                accent_hover: 0x3061d9,
                focus: 0x79a8ff,
                shadow: 0x00000066,
                error: 0xff6467,
                error_surface: 0x301214,
                warning: 0xffb900,
                warning_surface: 0x312108,
                success: 0x86dda7,
                success_surface: 0x163222,
            },
            ThemeMode::Light => Self {
                canvas: 0xfcfcfc,
                library: 0xfcfcfc,
                sidebar: 0xfafafa,
                surface: 0xffffff,
                text: 0x27272a,
                muted: 0x71717b,
                sidebar_muted: 0x71717b,
                border: 0xe4e4e7,
                input_border: 0xd4d4d8,
                form_border: 0xd4d4d8,
                hover: 0xf4f4f5,
                selection: 0xf4f4f5,
                message: 0xf4f4f5,
                accent: 0x1b4ed8,
                accent_hover: 0x3160db,
                focus: 0x1b4ed8,
                shadow: 0x00000014,
                error: 0xc10007,
                error_surface: 0xfcebec,
                warning: 0xbb4d00,
                warning_surface: 0xfcf4e8,
                success: 0x17683c,
                success_surface: 0xe4f4ea,
            },
        }
    }
}
