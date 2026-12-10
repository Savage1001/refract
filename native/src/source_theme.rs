use gpui::{App, rgba};
use gpui_component::{
    Theme, ThemeConfig,
    highlighter::{HighlightTheme, LanguageConfig, LanguageRegistry, ThemeStyle},
};
use refract_native::latex_syntax;
use serde_json::json;
use std::{rc::Rc, sync::Arc};

pub(super) fn init(cx: &mut App) {
    let config = LanguageConfig::new(
        latex_syntax::NAME,
        latex_syntax::language(),
        Vec::new(),
        latex_syntax::HIGHLIGHTS,
        "",
        "",
    );
    LanguageRegistry::singleton().register(latex_syntax::NAME, &config);

    #[cfg(not(target_os = "macos"))]
    let inter_loaded = {
        let data: &[u8] = include_bytes!("../fonts/Refract-Inter.ttc");
        match cx
            .text_system()
            .add_fonts(vec![std::borrow::Cow::Borrowed(data)])
        {
            Ok(()) => true,
            Err(error) => {
                eprintln!("Couldn’t load the bundled Inter font. {error}");
                false
            }
        }
    };
    let theme = Theme::global_mut(cx);
    #[cfg(not(target_os = "macos"))]
    if inter_loaded {
        Rc::make_mut(&mut theme.light_theme).font_family = Some("Refract Inter".into());
        Rc::make_mut(&mut theme.dark_theme).font_family = Some("Refract Inter".into());
    }
    configure(
        Rc::make_mut(&mut theme.light_theme),
        &HighlightTheme::default_light(),
        ["#1b4ed8", "#507447", "#996018", "#956434"],
        0xfcfcfc,
    );
    configure(
        Rc::make_mut(&mut theme.dark_theme),
        &HighlightTheme::default_dark(),
        ["#79a8ff", "#8fb58a", "#e5b567", "#d8ba8e"],
        0x0a0a0a,
    );
    let mode = theme.mode;
    Theme::change(mode, None, cx);
}

pub(super) fn set_editor_focus(focused: bool, cx: &mut App) {
    let theme = Theme::global(cx);
    let active_line = focused.then(|| match theme.mode {
        gpui_component::ThemeMode::Dark => rgba(0xf5f5f50a).into(),
        _ => rgba(0x27272a0a).into(),
    });
    if theme.highlight_theme.style.editor_active_line != active_line {
        Arc::make_mut(&mut Theme::global_mut(cx).highlight_theme)
            .style
            .editor_active_line = active_line;
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use gpui::{TestAppContext, rgb};
    use gpui_component::{ThemeMode, highlighter::SyntaxHighlighter, input::Rope};

    #[gpui::test]
    fn uses_the_refract_source_colors_in_light_and_dark_modes(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        cx.update(|app| {
            crate::initialize_app(app);
            let source = "\\textbf{a} $x$ % comment";
            let mut highlighter = SyntaxHighlighter::new(latex_syntax::NAME);
            highlighter.update(None, &Rope::from(source), None);
            for (mode, canvas, expected) in [
                (
                    ThemeMode::Light,
                    0xfcfcfc,
                    [0x1b4ed8, 0x956434, 0x996018, 0x507447],
                ),
                (
                    ThemeMode::Dark,
                    0x0a0a0a,
                    [0x79a8ff, 0xd8ba8e, 0xe5b567, 0x8fb58a],
                ),
            ] {
                Theme::change(mode, None, app);
                assert_eq!(crate::Palette::for_theme(app).canvas, canvas);
                assert_eq!(Theme::global(app).overlay, rgba(0x00000066).into());
                assert!(
                    Theme::global(app)
                        .highlight_theme
                        .style
                        .editor_active_line
                        .is_none()
                );
                set_editor_focus(true, app);
                assert!(
                    Theme::global(app)
                        .highlight_theme
                        .style
                        .editor_active_line
                        .is_some()
                );
                set_editor_focus(false, app);
                assert!(
                    Theme::global(app)
                        .highlight_theme
                        .style
                        .editor_active_line
                        .is_none()
                );
                let styles = highlighter.styles(
                    &(0..source.len()),
                    Theme::global(app).highlight_theme.as_ref(),
                );
                for (offset, color) in [0, 7, 11, 15].into_iter().zip(expected) {
                    let style = styles
                        .iter()
                        .find(|(range, _)| range.contains(&offset))
                        .unwrap();
                    assert_eq!(style.1.color, Some(rgb(color).into()));
                }
            }
        });
    }
}

fn configure(
    config: &mut ThemeConfig,
    defaults: &HighlightTheme,
    colors: [&str; 4],
    editor_background: u32,
) {
    config.mono_font_family = Some(crate::monospace_font().into());
    let [surface, text, border, input, muted, ring] = match config.mode {
        gpui_component::ThemeMode::Dark => [
            "#111111", "#f5f5f5", "#191919", "#1e1e1e", "#818181", "#346bf1",
        ],
        _ => [
            "#ffffff", "#27272a", "#e4e4e7", "#d4d4d8", "#71717b", "#1b4ed8",
        ],
    };
    config.colors.background = Some(surface.into());
    config.colors.foreground = Some(text.into());
    config.colors.border = Some(border.into());
    config.colors.input = Some(input.into());
    config.colors.muted_foreground = Some(muted.into());
    config.colors.popover = Some(surface.into());
    config.colors.popover_foreground = Some(text.into());
    config.colors.overlay = Some("#00000066".into());
    config.colors.ring = Some(ring.into());
    let style = config
        .highlight
        .get_or_insert_with(|| defaults.style.clone());
    let [command, comment, math, bracket] = colors.map(|color| {
        serde_json::from_value::<ThemeStyle>(json!({"color": color})).expect("valid source color")
    });
    style.syntax.keyword = Some(command);
    style.syntax.comment = Some(comment);
    style.syntax.punctuation_special = Some(math);
    style.syntax.punctuation_bracket = Some(bracket);
    style.editor_background = Some(gpui::rgb(editor_background).into());
    style.editor_active_line = None;
}
