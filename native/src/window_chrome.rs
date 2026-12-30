use crate::Palette;
use gpui::{
    App, Bounds, ContentMask, Hsla, IntoElement, MouseButton, Pixels, TitlebarOptions, Window,
    WindowControlArea, canvas, div, fill, point, prelude::*, px, rgb, size, transparent_black,
};
use gpui_component::tooltip::Tooltip;
#[cfg(not(test))]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use refract_native::workspace_layout::WORKSPACE_HEADER_HEIGHT;
use std::sync::OnceLock;
use windows_sys::{
    Wdk::System::SystemServices::RtlGetVersion,
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::SystemInformation::OSVERSIONINFOW,
        UI::{
            HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                PostMessageW, SC_MAXIMIZE, SC_MINIMIZE, SC_RESTORE, SM_CYFRAME,
                SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW, WM_CLOSE, WM_NCDESTROY,
                WM_SETTINGCHANGE, WM_SYSCOMMAND,
            },
        },
    },
};

// The dimensions of the custom window controls on Windows.
const BUTTON_WIDTH: Pixels = px(45.);
const BUTTON_GAP: Pixels = px(1.);
const CONTROLS_WIDTH: Pixels = px(137.);
const SYMBOL_SIZE: Pixels = px(10.);

pub(super) fn titlebar_options() -> TitlebarOptions {
    TitlebarOptions {
        title: Some("Refract".into()),
        appears_transparent: true,
        ..Default::default()
    }
}

pub(super) fn watch_motion_preference(window: &Window, cx: &mut App) {
    let updates = hwnd(window).and_then(motion_setting_notifications);
    sync_motion_preference(cx);
    let Some(updates) = updates else {
        return;
    };
    cx.spawn(async move |cx| {
        while updates.recv().await.is_ok() {
            cx.update(sync_motion_preference);
        }
    })
    .detach();
}

fn motion_setting_notifications(handle: HWND) -> Option<async_channel::Receiver<()>> {
    let (changed, updates) = async_channel::bounded::<()>(1);
    let sender = Box::into_raw(Box::new(changed));
    // Install on the window's UI thread. The subclass takes ownership until WM_NCDESTROY.
    let installed =
        unsafe { SetWindowSubclass(handle, Some(motion_settings_changed), 0, sender as usize) };
    if installed == 0 {
        unsafe { drop(Box::from_raw(sender)) };
        return None;
    }
    Some(updates)
}

fn sync_motion_preference(cx: &mut App) {
    let mut enabled: windows_sys::core::BOOL = 0;
    // SPI_GETCLIENTAREAANIMATION writes a BOOL to the supplied pointer.
    let succeeded = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            (&mut enabled as *mut windows_sys::core::BOOL).cast(),
            0,
        )
    };
    if succeeded != 0 {
        cx.set_reduce_motion(enabled == 0);
    }
}

unsafe extern "system" fn motion_settings_changed(
    handle: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    let sender = data as *mut async_channel::Sender<()>;
    match message {
        WM_SETTINGCHANGE => {
            // Defer the GPUI update to its foreground executor, outside the window procedure.
            let _ = unsafe { &*sender }.try_send(());
        }
        WM_NCDESTROY => unsafe {
            let _ = RemoveWindowSubclass(handle, Some(motion_settings_changed), id);
            drop(Box::from_raw(sender));
        },
        _ => {}
    }
    unsafe { DefSubclassProc(handle, message, wparam, lparam) }
}

pub(super) fn controls_width(window: &Window) -> Pixels {
    if window.is_fullscreen() {
        px(0.)
    } else {
        CONTROLS_WIDTH
    }
}

pub(super) fn overlay(window: &Window, cx: &App, library: bool) -> Option<impl IntoElement> {
    if window.is_fullscreen() {
        return None;
    }
    // Follow the resolved app theme, not the OS appearance, so the caption
    // symbols stay legible when the user overrides the system appearance.
    // The palette text color interpolates during a theme cross-fade, so
    // the symbols fade with the rest of the chrome instead of snapping.
    let palette = Palette::for_theme(cx);
    let symbol = rgb(palette.text).into();
    let highlight = rgb(palette.text).into();
    let toggle = if window.is_maximized() {
        CaptionButton::Restore
    } else {
        CaptionButton::Maximize
    };
    Some(
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(px(WORKSPACE_HEADER_HEIGHT))
            .flex()
            .justify_end()
            .when(library, |row| {
                row.child(drag_space(
                    px(WORKSPACE_HEADER_HEIGHT),
                    resize_strip(window),
                ))
            })
            .child(
                div()
                    .flex_none()
                    .h_full()
                    .flex()
                    .child(CaptionButton::Minimize.control(symbol, highlight))
                    .child(toggle.control(symbol, highlight))
                    .child(CaptionButton::Close.control(symbol, highlight)),
            ),
    )
}

pub(super) fn resize_strip(window: &Window) -> Pixels {
    if window.is_maximized() {
        return px(0.);
    }
    hwnd(window).map_or(px(5.), |handle| {
        // GPUI leaves the top resize frame to Windows when it has no control hitbox.
        let metrics = unsafe { GetSystemMetricsForDpi(SM_CYFRAME, GetDpiForWindow(handle)) };
        px((metrics + 1) as f32 / window.scale_factor())
    })
}

pub(super) fn drag_space(height: Pixels, inset: Pixels) -> impl IntoElement {
    div().flex_1().min_w(px(0.)).relative().h(height).child(
        div()
            .absolute()
            .left_0()
            .right_0()
            .top(inset)
            .bottom_0()
            // Leave the content's focus handler out of native caption events.
            .occlude()
            .window_control_area(WindowControlArea::Drag),
    )
}

#[derive(Clone, Copy)]
enum CaptionButton {
    Minimize,
    Maximize,
    Restore,
    Close,
}

impl CaptionButton {
    fn control(self, symbol: Hsla, highlight: Hsla) -> impl IntoElement {
        let (id, label, area) = match self {
            Self::Minimize => ("window-minimize", "Minimize", WindowControlArea::Min),
            Self::Maximize => ("window-maximize", "Maximize", WindowControlArea::Max),
            Self::Restore => ("window-restore", "Restore", WindowControlArea::Max),
            Self::Close => ("window-close", "Close", WindowControlArea::Close),
        };
        let spacing = if matches!(self, Self::Minimize) {
            px(0.)
        } else {
            BUTTON_GAP
        };
        let (hover, pressed, hover_symbol) = if matches!(self, Self::Close) {
            let close = Hsla::from(rgb(0xe81123));
            (
                close,
                close.opacity(0x98 as f32 / 255.),
                rgb(0xffffff).into(),
            )
        } else {
            (
                highlight.opacity(0x1a as f32 / 255.),
                highlight.opacity(0x33 as f32 / 255.),
                symbol,
            )
        };

        div()
            .id(id)
            .debug_selector(|| id.to_owned())
            .group(id)
            .occlude()
            .window_control_area(area)
            .h_full()
            .w(BUTTON_WIDTH + spacing)
            .flex_none()
            .flex()
            // Nonclient hit testing preserves the system maximize hover. Route
            // client and nonclient clicks through the same native commands.
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                self.invoke(window);
            })
            .tooltip(move |window, cx| Tooltip::new(label).build(window, cx))
            .child(
                div()
                    .id("face")
                    .h_full()
                    .flex_1()
                    .pl(spacing / 2.)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(symbol)
                    .group_hover(id, move |style| style.bg(hover).text_color(hover_symbol))
                    .group_active(id, move |style| style.bg(pressed).text_color(hover_symbol))
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |bounds, (), window, _| self.paint_symbol(bounds, window),
                        )
                        .size(SYMBOL_SIZE),
                    ),
            )
    }

    fn invoke(self, window: &Window) {
        let Some(handle) = hwnd(window) else { return };
        let (message, command) = match self {
            Self::Minimize => (WM_SYSCOMMAND, SC_MINIMIZE),
            Self::Maximize => (WM_SYSCOMMAND, SC_MAXIMIZE),
            Self::Restore => (WM_SYSCOMMAND, SC_RESTORE),
            // WM_CLOSE goes through the existing on_window_should_close handler.
            Self::Close => (WM_CLOSE, 0),
        };
        let _ = unsafe { PostMessageW(handle, message, command as WPARAM, 0) };
    }

    fn paint_symbol(self, bounds: Bounds<Pixels>, window: &mut Window) {
        let scale = window.scale_factor();
        let snap = |value: Pixels| (value * scale).round() / scale;
        let origin = point(snap(bounds.left()), snap(bounds.top()));
        let extent = snap(SYMBOL_SIZE);
        let stroke = snap(px(1.));
        let color = window.text_style().color;
        let square = |origin, side| Bounds::new(origin, size(side, side));
        let outline = |bounds| {
            fill(bounds, transparent_black())
                .border_widths(stroke)
                .border_color(color)
                .corner_radii(gpui::Corners::all(caption_corner(scale)))
        };
        match self {
            Self::Minimize => window.paint_quad(fill(
                Bounds::new(
                    origin + point(px(0.), snap(extent / 2.)),
                    size(extent, stroke),
                ),
                color,
            )),
            Self::Maximize => window.paint_quad(outline(square(origin, extent))),
            Self::Restore => {
                let shift = snap(px(2.));
                let front = square(origin + point(px(0.), shift), extent - shift);
                let rear = outline(square(origin + point(shift, px(0.)), extent - shift));
                // Expose only the part of the back square outside the front one.
                for bounds in [
                    Bounds::new(origin, size(extent, shift)),
                    Bounds::new(
                        origin + point(extent - shift, shift),
                        size(shift, extent - shift),
                    ),
                ] {
                    window.with_content_mask(Some(ContentMask { bounds }), |window| {
                        window.paint_quad(rear.clone());
                    });
                }
                window.paint_quad(outline(front));
            }
            Self::Close => {
                // Rasterize the close diagonals without antialiasing.
                // Fill each device-pixel row within half the diagonal stroke width.
                let to_logical = |pixels: i32| px(pixels as f32 / scale);
                let side = f32::from(extent * scale).round() as i32;
                let stroke_pixels = f32::from(stroke * scale);
                let width_adjustment = if color == Hsla::from(rgb(0xffffff)) {
                    1.1
                } else {
                    1.05
                };
                let radius = (stroke_pixels * width_adjustment * std::f32::consts::FRAC_1_SQRT_2)
                    .floor() as i32;
                for row in 0..side {
                    for center in [row, side - 1 - row] {
                        let left = (center - radius).max(0);
                        let right = (center + radius + 1).min(side);
                        window.paint_quad(fill(
                            Bounds::new(
                                origin + point(to_logical(left), to_logical(row)),
                                size(to_logical(right - left), to_logical(1)),
                            ),
                            color,
                        ));
                    }
                }
            }
        }
    }
}

fn caption_corner(scale: f32) -> Pixels {
    static WINDOWS_11: OnceLock<bool> = OnceLock::new();
    let rounded = *WINDOWS_11.get_or_init(|| {
        let mut version = OSVERSIONINFOW {
            dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        // RtlGetVersion returns an NTSTATUS; STATUS_SUCCESS is 0.
        let succeeded = unsafe { RtlGetVersion(&mut version) };
        succeeded == 0 && version.dwBuildNumber >= 22_000
    });
    px(if rounded {
        (1.5 * scale).floor() / scale
    } else {
        0.
    })
}

#[cfg(not(test))]
pub(super) fn hwnd(window: &Window) -> Option<HWND> {
    let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw()
    else {
        return None;
    };
    Some(handle.hwnd.get() as *mut _)
}

#[cfg(test)]
pub(super) fn hwnd(_: &Window) -> Option<HWND> {
    // GPUI's synthetic test windows have no OS handle.
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, HWND_MESSAGE, SendMessageW,
    };

    #[test]
    fn windows_settings_notifications_stop_when_the_window_is_destroyed() {
        // A message-only HWND exercises the real subclass without showing a desktop window.
        let handle = unsafe {
            CreateWindowExW(
                Default::default(),
                windows_sys::w!("STATIC"),
                ptr::null::<u16>(),
                Default::default(),
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        assert!(!handle.is_null(), "CreateWindowExW failed");
        let updates = motion_setting_notifications(handle).unwrap();
        unsafe {
            let _ = SendMessageW(handle, WM_SETTINGCHANGE, 0, 0);
            let _ = SendMessageW(handle, WM_SETTINGCHANGE, 0, 0);
        }
        assert_eq!(updates.try_recv(), Ok(()));
        assert_eq!(updates.try_recv(), Err(async_channel::TryRecvError::Empty));
        assert_ne!(unsafe { DestroyWindow(handle) }, 0, "DestroyWindow failed");
        assert_eq!(updates.try_recv(), Err(async_channel::TryRecvError::Closed));
    }
}
