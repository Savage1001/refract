//! Single-source, platform-aware catalog of Refract's user-facing
//! keyboard shortcuts, shown read-only in Settings → Keybinds.
//!
//! Bindings are declared once as token chords and formatted per
//! platform (`Ctrl`/`Shift`/`Alt` on Windows/Linux, `⌃`/`⇧`/`⌥` and
//! `⌘` for the platform command key on macOS), so the Settings list
//! cannot drift from the `KeyBinding::new` registrations and keydown
//! handlers in the rest of `native/src/`. Keep entries here in sync
//! when those registrations change; the unit tests pin the
//! project-tab actions against this catalog.

/// One key (or modifier) in a shortcut chord.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KeyToken {
    /// Always the Ctrl key (`⌃` on macOS).
    Control,
    /// The platform command key: `Cmd` on macOS, `Ctrl` elsewhere.
    Command,
    Shift,
    Alt,
    Tab,
    Enter,
    Space,
    Escape,
    F3,
    PageUp,
    PageDown,
    ArrowLeft,
    ArrowRight,
    /// A literal key label such as `"A"`, `"1–8"`, or `"9"`.
    Text(&'static str),
}

/// Display label for a token on the given platform.
pub(super) fn token_label(token: KeyToken, macos: bool) -> &'static str {
    match token {
        KeyToken::Control => {
            if macos {
                "⌃"
            } else {
                "Ctrl"
            }
        }
        KeyToken::Command => {
            if macos {
                "⌘"
            } else {
                "Ctrl"
            }
        }
        KeyToken::Shift => {
            if macos {
                "⇧"
            } else {
                "Shift"
            }
        }
        KeyToken::Alt => {
            if macos {
                "⌥"
            } else {
                "Alt"
            }
        }
        KeyToken::Tab => "Tab",
        KeyToken::Enter => {
            if macos {
                "↵"
            } else {
                "Enter"
            }
        }
        KeyToken::Space => "Space",
        KeyToken::Escape => "Esc",
        KeyToken::F3 => "F3",
        KeyToken::PageUp => "PgUp",
        KeyToken::PageDown => "PgDn",
        KeyToken::ArrowLeft => "←",
        KeyToken::ArrowRight => "→",
        KeyToken::Text(text) => text,
    }
}

/// Format one chord (alternates are separate chords) for a platform.
pub(super) fn format_chord(chord: &[KeyToken], macos: bool) -> Vec<String> {
    chord
        .iter()
        .map(|token| token_label(*token, macos).to_owned())
        .collect()
}

/// One shortcut row with its chords already formatted for display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct KeybindEntry {
    pub(super) id: &'static str,
    pub(super) title: &'static str,
    pub(super) description: &'static str,
    /// Alternate bindings, each a chord of key labels in order.
    pub(super) chords: Vec<Vec<String>>,
    /// Lowercased typed-name aliases for every chord (`cmd+w`,
    /// `ctrl w`, `pageup`, …), so filtering matches key names typed
    /// on any platform, not just the formatted display labels.
    pub(super) aliases: String,
}

/// Typed-name aliases for a token, platform-independent: users type
/// `cmd`, `ctrl`, `option`, `return`, `pageup` regardless of the
/// symbols the catalog displays on their platform.
fn token_aliases(token: KeyToken) -> Vec<String> {
    match token {
        KeyToken::Control => vec!["ctrl".into(), "control".into(), "⌃".into()],
        KeyToken::Command => vec!["cmd".into(), "command".into(), "⌘".into()],
        KeyToken::Shift => vec!["shift".into(), "⇧".into()],
        KeyToken::Alt => vec!["alt".into(), "opt".into(), "option".into(), "⌥".into()],
        KeyToken::Tab => vec!["tab".into()],
        KeyToken::Enter => vec!["enter".into(), "return".into(), "↵".into()],
        KeyToken::Space => vec!["space".into()],
        KeyToken::Escape => vec!["esc".into(), "escape".into()],
        KeyToken::F3 => vec!["f3".into()],
        KeyToken::PageUp => vec!["pgup".into(), "pageup".into(), "page up".into()],
        KeyToken::PageDown => vec!["pgdn".into(), "pagedown".into(), "page down".into()],
        KeyToken::ArrowLeft => {
            vec![
                "left".into(),
                "arrowleft".into(),
                "arrow left".into(),
                "←".into(),
            ]
        }
        KeyToken::ArrowRight => {
            vec![
                "right".into(),
                "arrowright".into(),
                "arrow right".into(),
                "→".into(),
            ]
        }
        KeyToken::Text(text) => {
            let lowered = text.to_lowercase();
            let hyphenated = lowered.replace('–', "-");
            if hyphenated == lowered {
                vec![lowered]
            } else {
                vec![lowered, hyphenated]
            }
        }
    }
}

/// All `separator`-joined combinations picking one alias per token.
/// Chords have at most three tokens with at most four aliases each,
/// so this stays small.
fn alias_combinations(per_token: &[Vec<String>], separator: &str) -> Vec<String> {
    let mut combinations = vec![String::new()];
    for aliases in per_token {
        let mut next = Vec::with_capacity(combinations.len() * aliases.len());
        for prefix in &combinations {
            for alias in aliases {
                if prefix.is_empty() {
                    next.push(alias.clone());
                } else {
                    next.push(format!("{prefix}{separator}{alias}"));
                }
            }
        }
        combinations = next;
    }
    combinations
}

fn bindings_alias_text(bindings: &[&[KeyToken]]) -> String {
    let mut text = String::new();
    for chord in bindings {
        let per_token: Vec<Vec<String>> = chord.iter().map(|token| token_aliases(*token)).collect();
        let primaries: Vec<&str> = per_token
            .iter()
            .map(|aliases| aliases[0].as_str())
            .collect();
        text.push_str(&primaries.join("+"));
        text.push(' ');
        text.push_str(&primaries.join(" "));
        text.push(' ');
        // The platform command key also answers to the name of the
        // physical key it maps to on Windows/Linux (`ctrl+w` there,
        // `cmd+w` on macOS), so index that spelling as well.
        if chord.contains(&KeyToken::Command) {
            let ctrl_primaries: Vec<&str> = primaries
                .iter()
                .map(|primary| if *primary == "cmd" { "ctrl" } else { primary })
                .collect();
            text.push_str(&ctrl_primaries.join("+"));
            text.push(' ');
            text.push_str(&ctrl_primaries.join(" "));
            text.push(' ');
        }
        for aliases in &per_token {
            text.push_str(&aliases.join(" "));
            text.push(' ');
        }
        // Every typed-name combination for the chord
        // (`cmd+option+right`, `shift+return`, `command shift a`),
        // not just the primary spellings, plus the Ctrl spelling of
        // a Command chord (see the primary-variant handling above).
        for separator in ["+", " "] {
            for combination in alias_combinations(&per_token, separator) {
                text.push_str(&combination);
                text.push(' ');
            }
        }
        if chord.contains(&KeyToken::Command) {
            let ctrl_per_token: Vec<Vec<String>> = chord
                .iter()
                .map(|token| {
                    if *token == KeyToken::Command {
                        token_aliases(KeyToken::Control)
                    } else {
                        token_aliases(*token)
                    }
                })
                .collect();
            for separator in ["+", " "] {
                for combination in alias_combinations(&ctrl_per_token, separator) {
                    text.push_str(&combination);
                    text.push(' ');
                }
            }
        }
    }
    text
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct KeybindSection {
    pub(super) name: &'static str,
    pub(super) entries: Vec<KeybindEntry>,
}

fn entry(
    id: &'static str,
    title: &'static str,
    description: &'static str,
    bindings: &[&[KeyToken]],
    macos: bool,
) -> KeybindEntry {
    KeybindEntry {
        id,
        title,
        description,
        chords: bindings
            .iter()
            .map(|chord| format_chord(chord, macos))
            .collect(),
        aliases: bindings_alias_text(bindings),
    }
}

/// The full catalog for the current platform shape. `macos` selects
/// both the labels and the platform-specific alternate bindings
/// (for example `Cmd+Option+→` for the next tab on macOS).
pub(super) fn catalog(macos: bool) -> Vec<KeybindSection> {
    use KeyToken::*;
    // Ctrl+Tab and Ctrl+PgUp/PgDn cycle on every platform in
    // project_tabs::init; macOS additionally binds Cmd+Option+arrows.
    let next_tab: &[&[KeyToken]] = if macos {
        &[
            &[Control, Tab],
            &[Control, PageDown],
            &[Command, Alt, ArrowRight],
        ]
    } else {
        &[&[Control, Tab], &[Control, PageDown]]
    };
    let previous_tab: &[&[KeyToken]] = if macos {
        &[
            &[Control, Shift, Tab],
            &[Control, PageUp],
            &[Command, Alt, ArrowLeft],
        ]
    } else {
        &[&[Control, Shift, Tab], &[Control, PageUp]]
    };
    let command_suggestions: &[&[KeyToken]] = if macos {
        &[&[Command, Space], &[Control, Space]]
    } else {
        &[&[Control, Space]]
    };
    vec![
        KeybindSection {
            name: "PROJECT TABS",
            entries: vec![
                entry(
                    "project.search",
                    "Search projects & open tabs",
                    "Open the quick switcher to filter open tabs or open a library project",
                    &[&[Command, Shift, Text("A")]],
                    macos,
                ),
                entry(
                    "project.new",
                    "New project tab",
                    "Open a new tab to create or pick a project",
                    &[&[Command, Text("T")]],
                    macos,
                ),
                entry(
                    "project.close",
                    "Close active tab",
                    "Close the current project tab",
                    &[&[Command, Text("W")]],
                    macos,
                ),
                entry(
                    "project.reopen",
                    "Reopen closed tab",
                    "Restore the most recently closed project tab",
                    &[&[Command, Shift, Text("T")]],
                    macos,
                ),
                entry(
                    "project.next",
                    "Next project tab",
                    "Switch to the next open project tab",
                    next_tab,
                    macos,
                ),
                entry(
                    "project.previous",
                    "Previous project tab",
                    "Switch to the previous open project tab",
                    previous_tab,
                    macos,
                ),
                entry(
                    "project.jump",
                    "Jump to tab 1–8",
                    "Switch directly to a project tab by position",
                    &[&[Command, Text("1–8")]],
                    macos,
                ),
                entry(
                    "project.jump_last",
                    "Jump to last tab",
                    "Switch directly to the rightmost open project tab",
                    &[&[Command, Text("9")]],
                    macos,
                ),
                entry(
                    "project.move_left",
                    "Move active tab left",
                    "Reorder the active tab one slot to the left",
                    &[&[Control, Shift, PageUp]],
                    macos,
                ),
                entry(
                    "project.move_right",
                    "Move active tab right",
                    "Reorder the active tab one slot to the right",
                    &[&[Control, Shift, PageDown]],
                    macos,
                ),
            ],
        },
        KeybindSection {
            name: "EDITOR & FIND",
            entries: vec![
                entry(
                    "editor.save",
                    "Save active file",
                    "Save changes in the current LaTeX editor",
                    &[&[Command, Text("S")]],
                    macos,
                ),
                entry(
                    "editor.commands",
                    "LaTeX command suggestions",
                    "Open autocomplete for LaTeX commands",
                    command_suggestions,
                    macos,
                ),
                entry(
                    "find.open",
                    "Find in file",
                    "Open the in-file search bar",
                    &[&[Command, Text("F")]],
                    macos,
                ),
                entry(
                    "find.next",
                    "Find next match",
                    "Jump to the next search match",
                    &[&[F3], &[Enter]],
                    macos,
                ),
                entry(
                    "find.previous",
                    "Find previous match",
                    "Jump to the previous search match",
                    &[&[Shift, F3], &[Shift, Enter]],
                    macos,
                ),
                entry(
                    "find.close",
                    "Close find bar",
                    "Dismiss the in-file search bar",
                    &[&[Escape]],
                    macos,
                ),
            ],
        },
        KeybindSection {
            name: "PDF & ASSISTANT",
            entries: vec![
                entry(
                    "pdf.synctex",
                    "SyncTeX jump to source",
                    "Jump from the focused PDF page to its LaTeX source",
                    &[&[Enter], &[Space]],
                    macos,
                ),
                entry(
                    "chat.new",
                    "New chat",
                    "Start a new chat while the agent pane is visible",
                    &[&[Control, Shift, Text("O")]],
                    macos,
                ),
                entry(
                    "chat.new_line",
                    "New line in chat composer",
                    "Insert a line break without sending the prompt",
                    &[&[Shift, Enter]],
                    macos,
                ),
                entry(
                    "chat.quick_select_model",
                    "Quick-select AI model",
                    "Pick a model by position when the model picker is open",
                    &[&[Control, Text("1–9")]],
                    macos,
                ),
            ],
        },
    ]
}

/// Lowercased searchable text for an entry within its section:
/// title, description, section name, and each chord joined with `+`
/// (so queries like `ctrl+w` match the formatted key text).
fn entry_search_text(section: &str, entry: &KeybindEntry) -> String {
    let mut text = format!(
        "{} {} {} {}",
        section.to_lowercase(),
        entry.title.to_lowercase(),
        entry.description.to_lowercase(),
        entry.aliases
    );
    for chord in &entry.chords {
        text.push(' ');
        text.push_str(&chord.join("+").to_lowercase());
    }
    text
}

/// Filter sections to entries matching `query` (case-insensitive
/// substring over title, description, section, and key text).
/// Sections with no matches are dropped; an empty query returns the
/// catalog unchanged.
pub(super) fn filter_catalog(sections: &[KeybindSection], query: &str) -> Vec<KeybindSection> {
    let term = query.trim().to_lowercase();
    if term.is_empty() {
        return sections.to_vec();
    }
    sections
        .iter()
        .filter_map(|section| {
            let entries: Vec<KeybindEntry> = section
                .entries
                .iter()
                .filter(|entry| entry_search_text(section.name, entry).contains(&term))
                .cloned()
                .collect();
            (!entries.is_empty()).then_some(KeybindSection {
                name: section.name,
                entries,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_labels_are_platform_specific() {
        assert_eq!(token_label(KeyToken::Control, false), "Ctrl");
        assert_eq!(token_label(KeyToken::Control, true), "⌃");
        assert_eq!(token_label(KeyToken::Command, false), "Ctrl");
        assert_eq!(token_label(KeyToken::Command, true), "⌘");
        assert_eq!(token_label(KeyToken::Shift, false), "Shift");
        assert_eq!(token_label(KeyToken::Shift, true), "⇧");
        assert_eq!(token_label(KeyToken::Alt, false), "Alt");
        assert_eq!(token_label(KeyToken::Alt, true), "⌥");
        assert_eq!(token_label(KeyToken::Enter, false), "Enter");
        assert_eq!(token_label(KeyToken::Enter, true), "↵");
        assert_eq!(token_label(KeyToken::Escape, true), "Esc");
        assert_eq!(token_label(KeyToken::Text("9"), true), "9");
    }

    #[test]
    fn formatted_chords_follow_the_platform() {
        let windows = catalog(false);
        let macos = catalog(true);
        fn find<'a>(sections: &'a [KeybindSection], id: &str) -> &'a KeybindEntry {
            sections
                .iter()
                .flat_map(|section| &section.entries)
                .find(|entry| entry.id == id)
                .unwrap_or_else(|| panic!("missing catalog entry {id}"))
        }
        assert_eq!(
            find(&windows, "project.search").chords,
            vec![vec!["Ctrl", "Shift", "A"]]
        );
        assert_eq!(
            find(&macos, "project.search").chords,
            vec![vec!["⌘", "⇧", "A"]]
        );
        assert_eq!(
            find(&windows, "project.next").chords,
            vec![vec!["Ctrl", "Tab"], vec!["Ctrl", "PgDn"],]
        );
        assert_eq!(
            find(&macos, "project.next").chords,
            vec![vec!["⌃", "Tab"], vec!["⌃", "PgDn"], vec!["⌘", "⌥", "→"]]
        );
        assert_eq!(
            find(&windows, "project.previous").chords,
            vec![vec!["Ctrl", "Shift", "Tab"], vec!["Ctrl", "PgUp"]]
        );
        assert_eq!(
            find(&macos, "project.previous").chords,
            vec![
                vec!["⌃", "⇧", "Tab"],
                vec!["⌃", "PgUp"],
                vec!["⌘", "⌥", "←"]
            ]
        );
        assert_eq!(
            find(&windows, "editor.commands").chords,
            vec![vec!["Ctrl", "Space"]]
        );
        assert_eq!(
            find(&macos, "editor.commands").chords,
            vec![vec!["⌘", "Space"], vec!["⌃", "Space"]]
        );
        assert_eq!(
            find(&macos, "project.move_left").chords,
            vec![vec!["⌃", "⇧", "PgUp"]]
        );
    }

    #[test]
    fn filter_matches_title_description_section_and_keys() {
        let sections = catalog(false);

        let reopen = filter_catalog(&sections, "reopen");
        assert_eq!(reopen.len(), 1);
        assert_eq!(reopen[0].name, "PROJECT TABS");
        assert_eq!(reopen[0].entries.len(), 1);
        assert_eq!(reopen[0].entries[0].id, "project.reopen");

        let by_key = filter_catalog(&sections, "ctrl+w");
        assert_eq!(by_key.len(), 1);
        assert_eq!(by_key[0].entries[0].id, "project.close");

        // Section-name matches keep the whole section.
        let editor = filter_catalog(&sections, "EDITOR");
        assert_eq!(editor.len(), 1);
        assert_eq!(editor[0].entries.len(), 6);

        // Description matches are case-insensitive too.
        let pdf = filter_catalog(&sections, "focused pdf page");
        assert_eq!(pdf.len(), 1);
        assert_eq!(pdf[0].entries[0].id, "pdf.synctex");

        assert!(filter_catalog(&sections, "no-such-shortcut").is_empty());
        assert_eq!(filter_catalog(&sections, "  ").len(), sections.len());
    }

    #[test]
    fn typed_key_names_match_on_every_platform() {
        for macos in [false, true] {
            let sections = catalog(macos);
            let ids_for = |query: &str| {
                filter_catalog(&sections, query)
                    .iter()
                    .flat_map(|section| section.entries.iter().map(|entry| entry.id))
                    .collect::<Vec<_>>()
            };
            assert!(
                ids_for("cmd+w").contains(&"project.close"),
                "macos={macos}: cmd+w"
            );
            assert!(
                ids_for("ctrl w").contains(&"project.close"),
                "macos={macos}: ctrl w"
            );
            assert!(
                ids_for("cmd+shift+a").contains(&"project.search"),
                "macos={macos}: cmd+shift+a"
            );
            assert!(
                ids_for("ctrl+tab").contains(&"project.next"),
                "macos={macos}: ctrl+tab"
            );
            assert!(
                ids_for("enter").contains(&"find.next")
                    && ids_for("enter").contains(&"pdf.synctex"),
                "macos={macos}: enter"
            );
            let pageup = ids_for("pageup");
            assert!(
                pageup.contains(&"project.move_left"),
                "macos={macos}: pageup in {pageup:?}"
            );
            // PgUp/PgDn cycle on every platform in project_tabs::init
            // (the ctrl-pageup/ctrl-pagedown bindings are unconditional);
            // macOS additionally binds Cmd+Option+Left/Right.
            assert!(
                pageup.contains(&"project.previous"),
                "macos={macos}: pageup in {pageup:?}"
            );
            assert!(
                ids_for("escape").contains(&"find.close"),
                "macos={macos}: escape"
            );
            assert!(
                ids_for("pagedown").contains(&"project.move_right"),
                "macos={macos}: pagedown"
            );
            assert!(
                ids_for("pagedown").contains(&"project.next"),
                "macos={macos}: pagedown"
            );
            let option = ids_for("option");
            assert_eq!(
                option.contains(&"project.next"),
                macos,
                "macos={macos}: option only exists in the macOS chords"
            );
        }
    }

    #[test]
    fn typed_alias_combinations_match() {
        for macos in [false, true] {
            let sections = catalog(macos);
            let ids_for = |query: &str| {
                filter_catalog(&sections, query)
                    .iter()
                    .flat_map(|section| section.entries.iter().map(|entry| entry.id))
                    .collect::<Vec<_>>()
            };
            assert!(ids_for("ctrl+shift+o").contains(&"chat.new"));
            // Long typed names combine with the rest of the chord.
            assert!(
                ids_for("command+shift+a").contains(&"project.search"),
                "macos={macos}: command+shift+a"
            );
            assert!(
                ids_for("shift+return").contains(&"find.previous"),
                "macos={macos}: shift+return"
            );
            assert!(
                ids_for("shift+return").contains(&"chat.new_line"),
                "macos={macos}: shift+return"
            );
            assert!(
                ids_for("page down").contains(&"project.move_right"),
                "macos={macos}: page down"
            );
            assert!(
                ids_for("page down").contains(&"project.next"),
                "macos={macos}: page down"
            );
            // Hyphen ranges match the en-dash display ranges.
            assert!(
                ids_for("ctrl+1-8").contains(&"project.jump"),
                "macos={macos}: ctrl+1-8"
            );
            assert!(
                ids_for("cmd+1-8").contains(&"project.jump"),
                "macos={macos}: cmd+1-8"
            );
            assert!(
                ids_for("ctrl+1\u{2013}9").contains(&"chat.quick_select_model"),
                "macos={macos}: ctrl+1-9 (en dash)"
            );
            // Cmd+Option+arrows are macOS-only next/previous chords.
            assert_eq!(
                ids_for("cmd+option+right").contains(&"project.next"),
                macos,
                "macos={macos}: cmd+option+right"
            );
            assert_eq!(
                ids_for("cmd+option+left").contains(&"project.previous"),
                macos,
                "macos={macos}: cmd+option+left"
            );
        }
    }

    #[test]
    fn every_project_tab_action_is_in_the_catalog() {
        // Keep in sync with the actions! list in project_tabs.rs and
        // its init() bindings in both platform shapes.
        let expected = [
            "project.search",
            "project.new",
            "project.close",
            "project.reopen",
            "project.next",
            "project.previous",
            "project.jump",
            "project.jump_last",
            "project.move_left",
            "project.move_right",
        ];
        for macos in [false, true] {
            let ids: Vec<&str> = catalog(macos)
                .iter()
                .flat_map(|section| &section.entries)
                .map(|entry| entry.id)
                .collect();
            for id in expected {
                assert!(ids.contains(&id), "catalog(macos={macos}) is missing {id}");
            }
        }
    }
}
