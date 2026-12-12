use gpui::{App, Window, px, rgb};
use gpui_component::{
    Theme, ThemeMode,
    scroll::{Scrollbar, ScrollbarHandle, ScrollbarMode},
};
use refract_native::theme_preference::ThemePreference;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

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
    /// Settings card fill (themed surface behind section rows).
    pub(super) card: u32,
    /// Recessed well behind the theme segmented control.
    pub(super) theme_track: u32,
    /// Sliding thumb fill in the theme segmented control.
    pub(super) theme_thumb: u32,
    /// Sliding thumb border in the theme segmented control.
    pub(super) theme_thumb_border: u32,
    /// Elevated floating-sheet surface (agent pane in both modes).
    pub(super) sheet_bg: u32,
    /// Crisp 1px rim for the sheet, grab pill, bubbles, and composer capsule.
    pub(super) sheet_rim: u32,
    /// Floating composer capsule / thinking pill surface.
    pub(super) capsule_bg: u32,
}

/// Per-channel linear interpolation between two packed `0xRRGGBB` colors.
/// `t` is clamped to `0..=1`; callers apply their own easing. Shared by
/// [`Palette::lerp`] (theme cross-fades) and interactive highlights such
/// as the chat grab pill and workspace dividers.
pub(super) fn mix_color(from: u32, to: u32, t: f32) -> u32 {
    let t = t.clamp(0., 1.);
    let channel = |shift: u32| {
        let from = ((from >> shift) & 0xff) as f32;
        let to = ((to >> shift) & 0xff) as f32;
        (from + (to - from) * t).round().clamp(0., 255.) as u32
    };
    (channel(16) << 16) | (channel(8) << 8) | channel(0)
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
            hover: 0x262626,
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
            sheet_bg: 0x0f0f11,
            sheet_rim: 0x232326,
            capsule_bg: 0x161618,
            card: 0x0a0a0a,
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
            hover: 0xe9e9ec,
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
            sheet_bg: 0xffffff,
            sheet_rim: 0xe4e4e7,
            capsule_bg: 0xffffff,
            card: 0xfafafa,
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
            mix_color(from, to, t)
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
            card: mix(from.card, to.card, t),
            theme_track: mix(from.theme_track, to.theme_track, t),
            theme_thumb: mix(from.theme_thumb, to.theme_thumb, t),
            theme_thumb_border: mix(from.theme_thumb_border, to.theme_thumb_border, t),
            sheet_bg: mix(from.sheet_bg, to.sheet_bg, t),
            sheet_rim: mix(from.sheet_rim, to.sheet_rim, t),
            capsule_bg: mix(from.capsule_bg, to.capsule_bg, t),
        }
    }
}

/// An in-flight light ↔ dark cross-fade. `from_palette` is the palette as
/// it was when the transition began — which may itself be a mid-flight
/// interpolation — so reversing direction mid-fade stays continuous.
#[derive(Clone, Copy)]
pub(super) struct ThemeTransition {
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
    /// The last interpolated palette written into the gpui_component
    /// theme colors, to avoid rewriting identical values every frame.
    applied_palette: Option<Palette>,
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
            applied_palette: None,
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
    // A fade to this same target is already in flight (or has elapsed
    // but not settled yet): keep its original clock and origin instead
    // of restarting it. Duplicate system-appearance notifications and
    // an explicit-to-System switch resolving to the same mode must not
    // extend the fade, and an elapsed fade must still settle (and be
    // reported) exactly once by the next tick. Reduced motion falls
    // through so the switch snaps immediately below. The applied
    // interpolated colors stay valid because `Theme::change` is not
    // called again on this path.
    if !cx.reduce_motion() && theme_transition(cx).is_some_and(|transition| transition.to == target)
    {
        cx.global_mut::<ThemeState>().preference = preference;
        return;
    }
    let from_palette = Palette::for_theme(cx);
    Theme::change(target, window, cx);
    let target_palette = Palette::for_mode(target);
    let transition = if cx.reduce_motion() || from_palette == target_palette {
        None
    } else {
        Some(ThemeTransition {
            from_palette,
            to: target,
            started_at: cx.background_executor().now(),
            duration: THEME_TRANSITION_DURATION,
        })
    };
    let animating = transition.is_some();
    {
        let state = cx.global_mut::<ThemeState>();
        state.preference = preference;
        state.transition = transition;
        // `Theme::change` above replaced the gpui_component colors, so
        // any previously applied interpolated palette no longer
        // describes them. Clearing the cache forces the frame-0 write
        // below (and the next fade's first write) instead of letting
        // the dedup guard in `apply_interpolated_theme_colors` skip it
        // when the origin happens to equal the stale cached palette.
        state.applied_palette = None;
    }
    if animating {
        // Start the gpui_component colors from the palette on screen so
        // the first painted frame after the switch is the fade origin,
        // not the target theme.
        apply_interpolated_theme_colors(cx, from_palette);
    }
}

/// Cross-fade the `gpui_component` theme colors (and the editor
/// background) to match an interpolated [`Palette`], so Select
/// dropdowns, buttons, and the editor fade in lockstep with
/// Palette-painted surfaces instead of snapping when the mode flips.
/// The exact target theme is restored by `Theme::change` on settling.
///
/// Writes go through `Theme::global_mut` without a window refresh:
/// this runs at the start of a render pass, which paints the new
/// colors in the same frame. (`Theme::update` would refresh every
/// window, re-dirtying the window mid-render and spinning frames
/// until the fade elapses.) Token-based components keep the target
/// tokens until settling restores them exactly via `Theme::change`.
fn apply_interpolated_theme_colors(cx: &mut App, palette: Palette) {
    if theme_state(cx).and_then(|state| state.applied_palette) == Some(palette) {
        return;
    }
    {
        let theme = Theme::global_mut(cx);
        theme.colors.background = rgb(palette.surface).into();
        theme.colors.foreground = rgb(palette.text).into();
        theme.colors.border = rgb(palette.border).into();
        theme.colors.input = rgb(palette.input_border).into();
        theme.colors.muted_foreground = rgb(palette.muted).into();
        theme.colors.popover = rgb(palette.surface).into();
        theme.colors.popover_foreground = rgb(palette.text).into();
        theme.colors.ring = rgb(palette.accent).into();
        Arc::make_mut(&mut theme.highlight_theme)
            .style
            .editor_background = Some(rgb(palette.canvas).into());
    }
    cx.global_mut::<ThemeState>().applied_palette = Some(palette);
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
    let state = cx.global_mut::<ThemeState>();
    state.transition = None;
    state.applied_palette = None;
}

/// Whether a cross-fade is still in flight at this instant. Test-only:
/// production callers observe [`ThemeTransitionTick`] instead.
#[cfg(all(test, feature = "ui-tests"))]
pub(super) fn theme_transition_active(cx: &App) -> bool {
    theme_transition(cx)
        .is_some_and(|transition| transition.is_active_at(cx.background_executor().now()))
}

/// The outcome of one [`theme_transition_tick`]: whether a frame was
/// requested to keep the fade going, and whether this tick is the exact
/// frame on which an elapsed transition settled (reported once).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ThemeTransitionTick {
    pub(super) animating: bool,
    pub(super) settled: bool,
}

/// Drive the cross-fade from a render pass, before sampling palettes:
/// while a transition is in flight (and motion is allowed) interpolate
/// the `gpui_component` theme colors to the current palette and
/// schedule the next animation frame; once the duration has elapsed,
/// drop the transition, restore the exact target theme, and report
/// `settled` so callers can refresh theme-dependent state (editor
/// focus tint) for the settled theme.
pub(super) fn theme_transition_tick(window: &Window, cx: &mut App) -> ThemeTransitionTick {
    let tick = advance_theme_transition(cx, window.is_visible());
    if tick.animating {
        window.request_animation_frame();
    }
    tick
}

/// Advance the cross-fade state machine without touching the window:
/// interpolates theme colors while active, and on the exact frame the
/// duration elapses (or motion is reduced / the window hidden) drops
/// the transition and restores the exact target theme, reporting
/// `settled` once. Split from [`theme_transition_tick`] so tests can
/// drive it outside a render pass (`request_animation_frame` asserts
/// paint/prepaint phase).
pub(super) fn advance_theme_transition(cx: &mut App, window_visible: bool) -> ThemeTransitionTick {
    init_theme_state(cx);
    let Some(transition) = theme_transition(cx) else {
        return ThemeTransitionTick::default();
    };
    let now = cx.background_executor().now();
    if !transition.is_active_at(now) || cx.reduce_motion() || !window_visible {
        {
            let state = cx.global_mut::<ThemeState>();
            state.transition = None;
            state.applied_palette = None;
        }
        Theme::change(transition.to, None, cx);
        return ThemeTransitionTick {
            animating: false,
            settled: true,
        };
    }
    apply_interpolated_theme_colors(cx, Palette::for_theme(cx));
    ThemeTransitionTick {
        animating: true,
        settled: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_is_distinct_from_selection_in_both_themes() {
        for palette in [Palette::dark(), Palette::light()] {
            assert_ne!(palette.hover, palette.selection);
        }
    }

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

    /// Regression: `Theme::change` in a non-animating switch must
    /// invalidate the cached applied palette, or the next fade's
    /// frame-0 write is skipped when its origin equals the stale
    /// cache and gpui_component surfaces flash the target tokens.
    #[cfg(all(test, feature = "ui-tests"))]
    #[gpui::test]
    fn non_animating_switch_invalidates_the_applied_palette(cx: &mut gpui::TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        // Settle on Dark exactly (reduced motion: no fade, no cache).
        cx.update(|app| {
            set_theme_preference(app, None, ThemePreference::Dark, ThemeMode::Light);
        });
        cx.update(|app| app.set_reduce_motion(false));
        // Start Dark -> Light: frame 0 rewrites the gpui_component
        // colors from the Dark palette and caches it as applied.
        cx.update(|app| {
            set_theme_preference(app, None, ThemePreference::Light, ThemeMode::Dark);
        });
        cx.update(|app| {
            assert_eq!(
                Theme::global(app).background,
                rgb(Palette::dark().surface).into()
            );
        });
        // Toggle back at the same instant: the on-screen palette is
        // already Dark, so no fade starts, but `Theme::change` still
        // replaced the global colors and must drop the Dark cache.
        cx.update(|app| {
            set_theme_preference(app, None, ThemePreference::Dark, ThemeMode::Light);
        });
        // Toggle to Light again at the same instant: frame 0 must
        // paint the gpui_component colors from Dark, not leave the
        // Light tokens `Theme::change` just installed.
        cx.update(|app| {
            set_theme_preference(app, None, ThemePreference::Light, ThemeMode::Dark);
        });
        cx.update(|app| {
            assert_eq!(Palette::for_theme(app), Palette::dark());
            assert_eq!(
                Theme::global(app).background,
                rgb(Palette::dark().surface).into()
            );
        });
    }

    /// Regression: a duplicate system-appearance sync for the mode a
    /// fade is already heading to must not restart the fade clock.
    #[cfg(all(test, feature = "ui-tests"))]
    #[gpui::test]
    fn duplicate_system_sync_does_not_restart_an_in_flight_fade(cx: &mut gpui::TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        cx.update(|app| {
            set_theme_preference(app, None, ThemePreference::Dark, ThemeMode::Light);
        });
        cx.update(|app| app.set_reduce_motion(false));
        // Follow-system switch to Light starts a Dark -> Light fade.
        cx.update(|app| {
            set_theme_preference(app, None, ThemePreference::System, ThemeMode::Light);
        });
        cx.executor().advance_clock(Duration::from_millis(100));
        // A second appearance notification for the same Light mode.
        let applied = cx.update(|app| sync_system_theme(app, None, ThemeMode::Light));
        assert!(applied);
        // 250ms after the fade began (150ms after the duplicate): the
        // original 200ms fade has elapsed and settles on this tick. A
        // restarted clock would still be animating here.
        cx.executor().advance_clock(Duration::from_millis(150));
        let tick = cx.update(|app| advance_theme_transition(app, true));
        assert!(tick.settled && !tick.animating, "{tick:?}");
        cx.update(|app| {
            assert_eq!(theme_preference(app), ThemePreference::System);
            assert_eq!(Palette::for_theme(app), Palette::light());
        });
    }
}
