use gpui::{App, Window, px, rgb};
use gpui_component::{
    Theme, ThemeMode,
    scroll::{Scrollbar, ScrollbarHandle, ScrollbarMode},
};
use refract_native::theme_preference::ThemePreference;
use std::time::{Duration, Instant};

/// How long a light ↔ dark cross-fade runs when the resolved theme changes.
pub(super) const THEME_TRANSITION_DURATION: Duration = Duration::from_millis(200);

/// Ease-out cubic: fast start, gentle settle. Input is clamped to `0..=1`.
pub(super) fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0., 1.);
    1.0 - (1.0 - t).powi(3)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    /// Recessed well behind the theme segmented control.
    pub(super) theme_track: u32,
    /// Sliding thumb fill in the theme segmented control.
    pub(super) theme_thumb: u32,
    /// Sliding thumb border in the theme segmented control.
    pub(super) theme_thumb_border: u32,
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
    pub(super) fn dark() -> Self {
        Self {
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
            theme_track: 0x050505,
            theme_thumb: 0x1e1e1e,
            theme_thumb_border: 0x333333,
        }
    }

    pub(super) fn light() -> Self {
        Self {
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
            theme_track: 0xededf0,
            theme_thumb: 0xffffff,
            theme_thumb_border: 0xd4d4d8,
        }
    }

    pub(super) fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Dark => Self::dark(),
            ThemeMode::Light => Self::light(),
        }
    }

    /// The palette to paint with right now: the exact palette for the
    /// current [`ThemeMode`], or an interpolation between the palette the
    /// current cross-fade started from and its target while a transition
    /// is in flight.
    pub(super) fn for_theme(cx: &App) -> Self {
        if let Some(transition) = theme_transition(cx) {
            let target = Self::for_mode(transition.to);
            let progress = transition.progress(cx.background_executor().now());
            if progress >= 1.0 {
                return target;
            }
            return Self::lerp(transition.from_palette, target, progress);
        }
        Self::for_mode(Theme::global(cx).mode)
    }

    /// Per-channel linear interpolation between `from` and `to`, eased
    /// with ease-out cubic. `t` at or below `0` yields `from` exactly and
    /// `t` at or above `1` yields `to` exactly. The packed `shadow` color
    /// interpolates its alpha channel as well; every other field is
    /// `0xRRGGBB`.
    pub(super) fn lerp(from: Self, to: Self, t: f32) -> Self {
        let t = ease_out_cubic(t);
        fn mix(from: u32, to: u32, t: f32) -> u32 {
            let channel = |shift: u32| {
                let from = ((from >> shift) & 0xff) as f32;
                let to = ((to >> shift) & 0xff) as f32;
                (from + (to - from) * t).round().clamp(0., 255.) as u32
            };
            (channel(16) << 16) | (channel(8) << 8) | channel(0)
        }
        fn mix_rgba(from: u32, to: u32, t: f32) -> u32 {
            let channel = |shift: u32| {
                let from = ((from >> shift) & 0xff) as f32;
                let to = ((to >> shift) & 0xff) as f32;
                (from + (to - from) * t).round().clamp(0., 255.) as u32
            };
            (channel(24) << 24) | (channel(16) << 16) | (channel(8) << 8) | channel(0)
        }
        Self {
            canvas: mix(from.canvas, to.canvas, t),
            library: mix(from.library, to.library, t),
            sidebar: mix(from.sidebar, to.sidebar, t),
            surface: mix(from.surface, to.surface, t),
            text: mix(from.text, to.text, t),
            muted: mix(from.muted, to.muted, t),
            sidebar_muted: mix(from.sidebar_muted, to.sidebar_muted, t),
            border: mix(from.border, to.border, t),
            input_border: mix(from.input_border, to.input_border, t),
            form_border: mix(from.form_border, to.form_border, t),
            hover: mix(from.hover, to.hover, t),
            selection: mix(from.selection, to.selection, t),
            message: mix(from.message, to.message, t),
            accent: mix(from.accent, to.accent, t),
            accent_hover: mix(from.accent_hover, to.accent_hover, t),
            focus: mix(from.focus, to.focus, t),
            shadow: mix_rgba(from.shadow, to.shadow, t),
            error: mix(from.error, to.error, t),
            error_surface: mix(from.error_surface, to.error_surface, t),
            warning: mix(from.warning, to.warning, t),
            warning_surface: mix(from.warning_surface, to.warning_surface, t),
            success: mix(from.success, to.success, t),
            success_surface: mix(from.success_surface, to.success_surface, t),
            theme_track: mix(from.theme_track, to.theme_track, t),
            theme_thumb: mix(from.theme_thumb, to.theme_thumb, t),
            theme_thumb_border: mix(from.theme_thumb_border, to.theme_thumb_border, t),
        }
    }
}

/// An in-flight light ↔ dark cross-fade. `from_palette` is the palette as
/// it was when the transition began — which may itself be a mid-flight
/// interpolation — so reversing direction mid-fade stays continuous.
#[derive(Clone, Copy)]
pub(super) struct ThemeTransition {
    /// The mode the fade is leaving; retained alongside `from_palette`
    /// (which captures mid-flight interpolations) for inspection.
    #[allow(dead_code)]
    pub(super) from: ThemeMode,
    pub(super) from_palette: Palette,
    pub(super) to: ThemeMode,
    pub(super) started_at: Instant,
    pub(super) duration: Duration,
}

impl ThemeTransition {
    fn progress(self, now: Instant) -> f32 {
        if self.duration.is_zero() {
            return 1.0;
        }
        (now.saturating_duration_since(self.started_at).as_secs_f32() / self.duration.as_secs_f32())
            .clamp(0., 1.)
    }

    pub(super) fn is_active_at(self, now: Instant) -> bool {
        self.progress(now) < 1.0
    }
}

/// App-global theme preference plus its in-flight transition. Installed by
/// `init_theme_state` (from `initialize_app`) and updated by
/// `set_theme_preference`; read by `Palette::for_theme` during render.
pub(super) struct ThemeState {
    preference: ThemePreference,
    transition: Option<ThemeTransition>,
}

impl gpui::Global for ThemeState {}

fn theme_state(cx: &App) -> Option<&ThemeState> {
    cx.try_global::<ThemeState>()
}

fn theme_transition(cx: &App) -> Option<ThemeTransition> {
    theme_state(cx).and_then(|state| state.transition)
}

/// Install the default (follow-the-system, no transition) theme state if
/// none is installed yet. Safe to call on every app initialization.
pub(super) fn init_theme_state(cx: &mut App) {
    if !cx.has_global::<ThemeState>() {
        cx.set_global(ThemeState {
            preference: ThemePreference::System,
            transition: None,
        });
    }
}

/// The persisted preference currently in force; `System` when no theme
/// state has been installed.
pub(super) fn theme_preference(cx: &App) -> ThemePreference {
    theme_state(cx).map_or(ThemePreference::System, |state| state.preference)
}

/// Record `preference` as the one in force without changing the applied
/// theme or starting a transition. Used to seed the saved preference at
/// startup before the first window exists.
pub(super) fn install_theme_preference(cx: &mut App, preference: ThemePreference) {
    init_theme_state(cx);
    cx.global_mut::<ThemeState>().preference = preference;
}

/// Resolve a preference against a system appearance: explicit Light/Dark
/// win; System takes the system mode.
pub(super) fn resolved_theme_mode(
    preference: ThemePreference,
    system_mode: ThemeMode,
) -> ThemeMode {
    match preference.explicit_dark() {
        Some(true) => ThemeMode::Dark,
        Some(false) => ThemeMode::Light,
        None => system_mode,
    }
}

/// The explicit mode a preference asks for, if any.
pub(super) fn explicit_theme_mode(preference: ThemePreference) -> Option<ThemeMode> {
    match preference.explicit_dark() {
        Some(true) => Some(ThemeMode::Dark),
        Some(false) => Some(ThemeMode::Light),
        None => None,
    }
}

/// Apply `preference` (resolved against `system_mode`) as the new theme:
/// switches the `gpui_component` theme immediately and, unless reduced
/// motion is enabled or the palette already matches the target, begins a
/// [`THEME_TRANSITION_DURATION`] cross-fade from the palette currently on
/// screen. A change requested mid-fade captures the current interpolated
/// palette, so reversing direction feels continuous.
pub(super) fn set_theme_preference(
    cx: &mut App,
    window: Option<&mut Window>,
    preference: ThemePreference,
    system_mode: ThemeMode,
) {
    init_theme_state(cx);
    let target = resolved_theme_mode(preference, system_mode);
    let from_palette = Palette::for_theme(cx);
    let from_mode = Theme::global(cx).mode;
    Theme::change(target, window, cx);
    let target_palette = Palette::for_mode(target);
    let transition = if cx.reduce_motion() || from_palette == target_palette {
        None
    } else {
        Some(ThemeTransition {
            from: from_mode,
            from_palette,
            to: target,
            started_at: cx.background_executor().now(),
            duration: THEME_TRANSITION_DURATION,
        })
    };
    let state = cx.global_mut::<ThemeState>();
    state.preference = preference;
    state.transition = transition;
}

/// Follow a system appearance change: re-applies the theme only when the
/// active preference is [`ThemePreference::System`]; an explicit Light or
/// Dark preference is left untouched. Returns whether the theme applies.
pub(super) fn sync_system_theme(
    cx: &mut App,
    window: Option<&mut Window>,
    system_mode: ThemeMode,
) -> bool {
    if !theme_preference(cx).is_system() {
        return false;
    }
    set_theme_preference(cx, window, ThemePreference::System, system_mode);
    true
}

/// Apply the installed preference immediately, without a cross-fade: used
/// for the first window, before anything is on screen. System resolves
/// against the window (or the app) appearance.
pub(super) fn apply_theme_preference(window: Option<&mut Window>, cx: &mut App) {
    init_theme_state(cx);
    let preference = theme_preference(cx);
    let system_mode = window
        .as_ref()
        .map(|window| ThemeMode::from(window.appearance()))
        .unwrap_or_else(|| ThemeMode::from(cx.window_appearance()));
    let target = resolved_theme_mode(preference, system_mode);
    Theme::change(target, window, cx);
    cx.global_mut::<ThemeState>().transition = None;
}

/// Whether a cross-fade is still in flight at this instant.
pub(super) fn theme_transition_active(cx: &App) -> bool {
    theme_transition(cx)
        .is_some_and(|transition| transition.is_active_at(cx.background_executor().now()))
}

/// Drive the cross-fade from a render pass: while a transition is in
/// flight (and motion is allowed) schedule the next animation frame;
/// once the duration has elapsed, drop the transition so the exact
/// target palette applies and no further frames are requested. Returns
/// whether a frame was requested. Callers that also refresh editor state
/// can compare [`theme_transition_active`] before and after the tick.
pub(super) fn theme_transition_tick(window: &Window, cx: &mut App) -> bool {
    init_theme_state(cx);
    let Some(transition) = theme_transition(cx) else {
        return false;
    };
    let now = cx.background_executor().now();
    if !transition.is_active_at(now) {
        cx.global_mut::<ThemeState>().transition = None;
        return false;
    }
    if cx.reduce_motion() || !window.is_visible() {
        cx.global_mut::<ThemeState>().transition = None;
        return false;
    }
    window.request_animation_frame();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lerp_endpoints_match_the_source_palettes() {
        let (dark, light) = (Palette::dark(), Palette::light());
        assert_eq!(Palette::lerp(dark, light, 0.0), dark);
        assert_eq!(Palette::lerp(dark, light, 1.0), light);
        assert_eq!(Palette::lerp(light, dark, 0.0), light);
        assert_eq!(Palette::lerp(light, dark, 1.0), dark);
        // Out-of-range progress clamps to the endpoints.
        assert_eq!(Palette::lerp(dark, light, -1.0), dark);
        assert_eq!(Palette::lerp(dark, light, 2.0), light);
    }

    #[test]
    fn lerp_midpoint_stays_between_the_endpoints_without_overflow() {
        let (dark, light) = (Palette::dark(), Palette::light());
        let mid = Palette::lerp(dark, light, 0.5);
        let channels = |value: u32| ((value >> 16) & 0xff, (value >> 8) & 0xff, value & 0xff);
        for (from, to, got) in [
            (dark.canvas, light.canvas, mid.canvas),
            (dark.text, light.text, mid.text),
            (dark.accent, light.accent, mid.accent),
            (dark.theme_track, light.theme_track, mid.theme_track),
            (dark.theme_thumb, light.theme_thumb, mid.theme_thumb),
        ] {
            let (fr, fg, fb) = channels(from);
            let (tr, tg, tb) = channels(to);
            let (gr, gg, gb) = channels(got);
            for (lo, hi, value) in [(fr, tr, gr), (fg, tg, gg), (fb, tb, gb)] {
                assert!(
                    lo.min(hi) <= value && value <= hi.max(lo),
                    "{value} outside {lo}..={hi}"
                );
            }
        }
        // The shadow alpha (the low byte of 0xRRGGBBAA) interpolates
        // too: 0x66 dark, 0x14 light.
        let alpha = mid.shadow & 0xff;
        assert!((0x14..=0x66).contains(&alpha), "alpha {alpha:#x}");
        assert_eq!(mid.shadow >> 8, 0);
    }

    #[test]
    fn ease_out_cubic_starts_fast_and_settles() {
        assert_eq!(ease_out_cubic(0.0), 0.0);
        assert_eq!(ease_out_cubic(1.0), 1.0);
        assert!((ease_out_cubic(0.5) - 0.875).abs() < 1e-6);
        assert!(ease_out_cubic(0.25) > 0.25);
        assert_eq!(ease_out_cubic(-1.0), 0.0);
        assert_eq!(ease_out_cubic(2.0), 1.0);
    }

    #[test]
    fn resolved_modes_follow_the_preference_rules() {
        assert_eq!(
            resolved_theme_mode(ThemePreference::System, ThemeMode::Dark),
            ThemeMode::Dark
        );
        assert_eq!(
            resolved_theme_mode(ThemePreference::System, ThemeMode::Light),
            ThemeMode::Light
        );
        assert_eq!(
            resolved_theme_mode(ThemePreference::Dark, ThemeMode::Light),
            ThemeMode::Dark
        );
        assert_eq!(
            resolved_theme_mode(ThemePreference::Light, ThemeMode::Dark),
            ThemeMode::Light
        );
    }
}
