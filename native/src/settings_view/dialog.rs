use super::*;

impl SettingsDialog {
    fn tab_switcher(&self, library: WeakEntity<Library>, palette: Palette) -> impl IntoElement {
        let container_bg = palette.card;
        let key_library = library.clone();
        let action_library = library.clone();
        let general_focus = self.general_focus.clone();
        let keybinds_focus = self.keybinds_focus.clone();
        let action_general_focus = self.general_focus.clone();
        let action_keybinds_focus = self.keybinds_focus.clone();
        div()
            .id("settings-tabs")
            .debug_selector(|| "settings-tabs".into())
            .key_context("RefractSettingsTabs")
            .role(gpui::Role::TabList)
            .aria_label("Settings pages")
            .flex()
            .items_center()
            .gap(px(2.))
            .p(px(3.))
            .rounded(px(8.))
            .border_1()
            .border_color(rgb(palette.border))
            .bg(rgb(container_bg))
            // Enter/Space arrive as the ActivateSettingsTab action
            // (bound in this context in init), which dispatches ahead
            // of the dialog layer's Confirm action. Arrows have no
            // competing binding and are handled in capture here.
            .on_action(move |_: &ActivateSettingsTab, window, cx| {
                let focused_tab = if action_general_focus.is_focused(window) {
                    Some(SettingsTab::General)
                } else if action_keybinds_focus.is_focused(window) {
                    Some(SettingsTab::Keybinds)
                } else {
                    None
                };
                if let Some(tab) = focused_tab {
                    cx.stop_propagation();
                    let _ = action_library.update(cx, |library, cx| {
                        library.switch_settings_tab(tab, window, cx);
                    });
                }
            })
            .capture_key_down(move |event: &KeyDownEvent, window, cx| {
                let modifiers = &event.keystroke.modifiers;
                if modifiers.control || modifiers.platform || modifiers.alt || modifiers.shift {
                    return;
                }
                let focused_tab = if general_focus.is_focused(window) {
                    Some(SettingsTab::General)
                } else if keybinds_focus.is_focused(window) {
                    Some(SettingsTab::Keybinds)
                } else {
                    None
                };
                let Some(focused_tab) = focused_tab else {
                    return;
                };
                let (target, target_focus) = match event.keystroke.key.as_str() {
                    "left" | "right" => match focused_tab {
                        SettingsTab::General => {
                            (SettingsTab::Keybinds, Some(keybinds_focus.clone()))
                        }
                        SettingsTab::Keybinds => {
                            (SettingsTab::General, Some(general_focus.clone()))
                        }
                    },
                    _ => return,
                };
                cx.stop_propagation();
                window.prevent_default();
                let _ = key_library.update(cx, |library, cx| {
                    library.switch_settings_tab(target, window, cx);
                });
                if let Some(focus) = &target_focus {
                    window.focus(focus, cx);
                }
            })
            .child(self.tab_button(
                SettingsTab::General,
                "General",
                "settings-tab-general",
                &self.general_focus,
                library.clone(),
                palette,
            ))
            .child(self.tab_button(
                SettingsTab::Keybinds,
                "Keybinds",
                "settings-tab-keybinds",
                &self.keybinds_focus,
                library,
                palette,
            ))
    }

    fn tab_button(
        &self,
        tab: SettingsTab,
        label: &'static str,
        selector: &'static str,
        focus: &FocusHandle,
        library: WeakEntity<Library>,
        palette: Palette,
    ) -> impl IntoElement {
        let active = self.active_tab == tab;
        let click_library = library.clone();
        let border_color: gpui::Hsla = if active {
            rgb(palette.input_border).into()
        } else {
            gpui::transparent_black()
        };
        div()
            .id(selector)
            .debug_selector(move || selector.into())
            .role(gpui::Role::Tab)
            .aria_label(label)
            .aria_selected(active)
            .track_focus(focus)
            // Without this a focused-but-inactive tab is invisible:
            // the active styling shows selection, not keyboard focus.
            .focus_visible(move |style| style.border_color(rgb(palette.focus)))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .px(px(10.))
            .py(px(3.))
            .rounded(px(6.))
            .border_1()
            .border_color(border_color)
            .bg(gpui::transparent_black())
            .when(active, |button| {
                button
                    .bg(rgb(palette.selection))
                    .text_color(rgb(palette.text))
                    .font_weight(FontWeight::SEMIBOLD)
            })
            .when(!active, |button| {
                button
                    .text_color(rgb(palette.sidebar_muted))
                    .hover(|style| style.text_color(rgb(palette.text)))
            })
            .text_size(px(12.5))
            .line_height(px(17.))
            .cursor_pointer()
            .child(label)
            .on_click(move |_, window, app| {
                let _ = click_library.update(app, |library, cx| {
                    library.switch_settings_tab(tab, window, cx);
                });
            })
    }

    pub(super) fn header(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
    ) -> impl IntoElement {
        let switcher_library = library.clone();
        let close = move |window: &mut Window, app: &mut gpui::App| {
            let _ = library.update(app, |library, cx| {
                if library.settings.storage_move_task.is_some() {
                    // A projects-directory transfer owns the dialog
                    // until it finishes or is cancelled in the card.
                    return;
                }
                window.close_dialog(cx);
                library.settings_closed(window, cx);
            });
        };
        let keyboard_close = close.clone();
        div()
            .id("settings-header")
            .test_support()
            .debug_selector(|| "settings-header".into())
            .flex_none()
            .h(HEADER_HEIGHT)
            .flex()
            .items_center()
            .justify_between()
            .px(DIALOG_PADDING)
            .border_b_1()
            .border_color(rgb(palette.border))
            .child(DialogTitle::new().child(crate::dialog_title("Settings")))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .justify_center()
                    .child(self.tab_switcher(switcher_library, palette)),
            )
            .child(
                div()
                    .id("close-settings")
                    .debug_selector(|| "close-settings".into())
                    .role(gpui::Role::Button)
                    .aria_label("Close settings")
                    .track_focus(&self.close_focus)
                    .size(px(30.))
                    .rounded_md()
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(21.))
                    .line_height(px(24.))
                    .text_color(rgb(palette.muted))
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgb(palette.hover)).text_color(rgb(palette.text)))
                    .focus_visible(move |style| style.border_color(rgb(palette.focus)))
                    .when(self.storage_move_active, |button| {
                        button.opacity(0.45).cursor_default().tooltip(|window, cx| {
                            Tooltip::new("Finish or cancel the move to close Settings")
                                .build(window, cx)
                        })
                    })
                    .child("×")
                    .on_click(move |_, window, app| close(window, app))
                    .on_key_down(move |event: &KeyDownEvent, window, app| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            app.stop_propagation();
                            keyboard_close(window, app);
                        }
                    }),
            )
    }

    pub(super) fn contents(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        app: &gpui::App,
        width: Pixels,
        reveal: Option<ScrollEdge>,
        scroll: &ScrollHandle,
    ) -> impl IntoElement {
        let card_color = palette.card;
        let card = || {
            div()
                .rounded(px(10.))
                .border_1()
                .border_color(rgb(palette.border))
                .bg(rgb(card_color))
        };
        let reveal = reveal.as_ref();
        let account_reveal = match reveal {
            Some(ScrollEdge::AccountAction(focus)) => Some((focus, scroll)),
            _ => None,
        };
        if self.active_tab == SettingsTab::Keybinds {
            return self
                .keybinds_contents(
                    library,
                    palette,
                    app,
                    reveal_scroll(reveal, ScrollEdge::KeybindsEmptyClear, scroll),
                )
                .into_any_element();
        }
        div()
            .flex()
            .flex_col()
            .gap(px(20.))
            .child(settings_section(
                "APPEARANCE",
                card()
                    .debug_selector(|| "settings-appearance".into())
                    .child(self.appearance_row(
                        library.clone(),
                        palette,
                        app,
                        reveal_scroll(reveal, ScrollEdge::Appearance, scroll),
                    ))
                    .child(reveal_control(
                        self.top_bar_row(library.clone(), palette),
                        reveal_scroll(reveal, ScrollEdge::TopBar, scroll),
                    ))
                    .child(reveal_control(
                        self.stats_row(library.clone(), palette),
                        reveal_scroll(reveal, ScrollEdge::Stats, scroll),
                    )),
                palette,
            ))
            .child(settings_section(
                "STARTUP",
                card().debug_selector(|| "settings-startup".into()).child(
                    self.startup_row(palette, reveal_scroll(reveal, ScrollEdge::Startup, scroll)),
                ),
                palette,
            ))
            .child(settings_section(
                "STORAGE",
                card()
                    .debug_selector(|| "settings-storage".into())
                    .child(self.storage_row(
                        library.clone(),
                        palette,
                        app,
                        reveal_scroll(reveal, ScrollEdge::Storage, scroll),
                        reveal_scroll(reveal, ScrollEdge::StorageConfirmation, scroll),
                    )),
                palette,
            ))
            .child(settings_section(
                "AI PROVIDERS",
                card()
                    .child(reveal_control(
                        self.account
                            .contents(library.clone(), palette, account_reveal),
                        reveal_scroll(reveal, ScrollEdge::AccountSelector, scroll),
                    ))
                    .child(settings_divider(palette))
                    .child(self.antigravity_row(
                        library.clone(),
                        palette,
                        reveal_scroll(reveal, ScrollEdge::Antigravity, scroll),
                    ))
                    .child(settings_divider(palette))
                    .child(self.opencode_row(
                        library.clone(),
                        palette,
                        reveal_scroll(reveal, ScrollEdge::OpenCode, scroll),
                    )),
                palette,
            ))
            .when_some(self.titles.clone(), |body, fields| {
                body.child(settings_section(
                    "ASSISTANT",
                    card().child(reveal_control(
                        fields.contents(library.clone(), palette, width),
                        reveal_scroll(reveal, ScrollEdge::TitleModel, scroll),
                    )),
                    palette,
                ))
            })
            .child(settings_section(
                "UPDATES",
                card()
                    .debug_selector(|| "settings-updates".into())
                    .child(
                        settings_row().child(
                            settings_line()
                                .child(settings_details(
                                    "Update track",
                                    "Pre-release gets early builds; Stable gets tested releases.",
                                    None,
                                    None,
                                    palette,
                                ))
                                .child(
                                    reveal_control(
                                        settings_select(
                                            "settings-update-track",
                                            "Update track",
                                            &self.track_select,
                                            palette,
                                            px(150.),
                                            self.track_saving,
                                        ),
                                        reveal_scroll(reveal, ScrollEdge::Track, scroll),
                                    )
                                    .ml_auto(),
                                ),
                        ),
                    )
                    .child(settings_divider(palette))
                    .child(self.update_version_row(
                        library.clone(),
                        palette,
                        app,
                        reveal_scroll(reveal, ScrollEdge::Updates, scroll),
                    )),
                palette,
            ))
            .child(settings_section(
                "BLOODTEX",
                card().child(self.bloodtex.render(
                    library,
                    palette,
                    app,
                    reveal_scroll(reveal, ScrollEdge::BloodTex, scroll),
                )),
                palette,
            ))
            .into_any_element()
    }

    fn keybinds_contents(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        app: &gpui::App,
        scroll: Option<ScrollHandle>,
    ) -> impl IntoElement {
        let dark = Theme::global(app).mode.is_dark();
        let card_color = palette.card;
        let chip_fill: u32 = if dark { 0x18181b } else { 0xf4f4f5 };
        let query = self.keybinds_query.read(app).value().to_string();
        let sections = filter_catalog(&keybind_catalog(cfg!(target_os = "macos")), &query);
        if sections.is_empty() {
            div()
                .id("settings-keybinds-empty")
                .debug_selector(|| "settings-keybinds-empty".into())
                .rounded(px(10.))
                .border_1()
                .border_color(rgb(palette.border))
                .bg(rgb(card_color))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.))
                .py(px(28.))
                .px(px(16.))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(rgb(palette.muted))
                        .child(format!("No keybinds matching \"{}\"", query.trim())),
                )
                .child(reveal_control(
                    keybinds_clear_button(
                        "settings-keybinds-clear-filter",
                        &self.keybinds_empty_clear_focus,
                        library,
                        palette,
                    )
                    .label("Clear filter"),
                    scroll,
                ))
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(20.))
                .children(sections.iter().map(|section| {
                    let mut card = div()
                        .rounded(px(10.))
                        .border_1()
                        .border_color(rgb(palette.border))
                        .bg(rgb(card_color));
                    for (index, entry) in section.entries.iter().enumerate() {
                        if index > 0 {
                            card = card.child(settings_divider(palette));
                        }
                        card = card.child(keybind_row(entry, chip_fill, palette));
                    }
                    settings_section(section.name, card, palette)
                }))
                .into_any_element()
        }
    }

    /// The Keybinds filter bar, rendered pinned above the scroll
    /// area by `SettingsScroll::contents` so it stays reachable
    /// while the shortcut list scrolls.
    pub(super) fn keybinds_filter_bar(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        app: &gpui::App,
    ) -> impl IntoElement {
        let dark = Theme::global(app).mode.is_dark();
        let query = self.keybinds_query.read(app).value().to_string();
        div()
            .id("settings-keybinds-filter")
            .debug_selector(|| "settings-keybinds-filter".into())
            .flex()
            .items_center()
            .gap(px(8.))
            .h(px(34.))
            .rounded(px(8.))
            .border_1()
            .border_color(rgb(palette.input_border))
            .bg(rgb(if dark {
                palette.canvas
            } else {
                palette.surface
            }))
            .px(px(10.))
            .child(
                svg()
                    .path("refract/search.svg")
                    .size(px(14.))
                    .flex_none()
                    .text_color(rgb(palette.muted)),
            )
            .child(
                div().flex_1().min_w_0().h_full().child(
                    Input::new(&self.keybinds_query)
                        .aria_label("Filter keybinds")
                        .appearance(false)
                        .h_full()
                        .px(px(0.))
                        .text_size(px(13.)),
                ),
            )
            .when(!query.is_empty(), |bar| {
                bar.child(
                    keybinds_clear_button(
                        "settings-keybinds-clear",
                        &self.keybinds_clear_focus,
                        library,
                        palette,
                    )
                    .accessibility_label("Clear filter")
                    .flex_none()
                    .w(px(22.))
                    .h(px(22.))
                    .px(px(0.))
                    .text_color(rgb(palette.muted))
                    .child(svg().path("refract/close.svg").size(px(12.))),
                )
            })
    }

    fn antigravity_row(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        scroll: Option<ScrollHandle>,
    ) -> impl IntoElement {
        use AntigravityConnection::{NotInstalled, SignedIn, SignedOut, Unknown};

        let connection = self.antigravity_connection;
        let (status, subtitle) = match connection {
            SignedIn => (Some("Connected"), "Connected via shared Antigravity CLI"),
            SignedOut => (Some("Not connected"), "Sign in with Google to connect"),
            NotInstalled => (
                Some("Not installed"),
                "Sign in to download and install the Antigravity CLI",
            ),
            Unknown => (None, "Connects through the installed Antigravity CLI"),
        };
        let action = self
            .antigravity_action
            .unwrap_or(if connection == SignedIn {
                AntigravityAction::SignOut
            } else {
                AntigravityAction::SignIn
            });
        let busy = self.antigravity_action.is_some();
        let (id, label) = match (action, busy) {
            (AntigravityAction::SignOut, true) => ("settings-antigravity-sign-out", "Signing out…"),
            (AntigravityAction::SignOut, false) => ("settings-antigravity-sign-out", "Sign out"),
            (AntigravityAction::SignIn, true) => ("settings-antigravity-sign-in", "Signing in…"),
            (AntigravityAction::SignIn, false) => {
                ("settings-antigravity-sign-in", "Sign in with Google")
            }
        };
        let button = settings_button(id, palette)
            .label(label)
            .track_focus(&self.antigravity_sign_in_focus)
            .disabled(busy)
            .when(busy, |button| button.opacity(0.55).cursor_default())
            .when(action == AntigravityAction::SignOut, |button| {
                button.tooltip("Signing out disconnects the shared Antigravity account")
            })
            .on_click(move |_, window, app| {
                let _ = library.update(app, |library, cx| {
                    library.update_antigravity_connection(action, window, cx);
                });
            });
        settings_row()
            .child(
                settings_line()
                    .child(settings_details(
                        "Antigravity",
                        subtitle,
                        Some(Provider::Antigravity),
                        status.map(|status| {
                            settings_connection_pill(status, connection == SignedIn, palette)
                        }),
                        palette,
                    ))
                    .child(reveal_control(button, scroll).ml_auto()),
            )
            .when_some(self.antigravity_status.clone(), |row, status| {
                row.child(
                    settings_feedback(palette).child(
                        div()
                            .debug_selector(|| "settings-antigravity-feedback".into())
                            .when(!busy, |message| message.text_color(rgb(palette.warning)))
                            .child(status),
                    ),
                )
            })
    }

    fn opencode_row(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        scroll: Option<ScrollHandle>,
    ) -> impl IntoElement {
        let supported = opencode_install_supported();
        let (status, subtitle) = match (self.opencode_installed, supported) {
            (true, _) => ("Installed", "CLI detected on this device"),
            (false, true) => ("Not installed", "Install the OpenCode CLI to enable models"),
            (false, false) => (
                "Unavailable",
                "Automatic installation is unavailable on this platform.",
            ),
        };
        settings_row()
            .child(
                settings_line()
                    .child(settings_details(
                        "OpenCode",
                        subtitle,
                        Some(Provider::OpenCode),
                        Some(settings_connection_pill(
                            status,
                            self.opencode_installed,
                            palette,
                        )),
                        palette,
                    ))
                    .when(self.opencode_installed, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .ml_auto()
                                .text_size(px(12.))
                                .text_color(rgb(palette.muted))
                                .child("Active"),
                        )
                    })
                    .when(supported && !self.opencode_installed, |row| {
                        let label = if self.opencode_busy {
                            "Installing…"
                        } else {
                            "Install"
                        };
                        row.child(
                            reveal_control(
                                settings_button("settings-opencode-install", palette)
                                    .label(label)
                                    .accessibility_label(if self.opencode_busy {
                                        "Installing OpenCode…"
                                    } else {
                                        "Install OpenCode"
                                    })
                                    .track_focus(&self.opencode_install_focus)
                                    .disabled(self.opencode_busy)
                                    .when(self.opencode_busy, |button| {
                                        button.cursor_default().opacity(0.55)
                                    })
                                    .on_click(move |_, window, app| {
                                        let _ = library.update(app, |library, cx| {
                                            library.install_opencode(window, cx);
                                        });
                                    }),
                                scroll,
                            )
                            .ml_auto(),
                        )
                    }),
            )
            .when_some(self.opencode_error.clone(), |row, error| {
                row.child(
                    settings_feedback(palette)
                        .child(div().text_color(rgb(palette.warning)).child(error)),
                )
            })
    }

    fn storage_row(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        app: &gpui::App,
        scroll: Option<ScrollHandle>,
        confirmation_scroll: Option<ScrollHandle>,
    ) -> impl IntoElement {
        let busy =
            self.storage_move_active || self.storage_pick_active || self.storage_validate_active;
        let path_display = self.storage_projects_dir.display().to_string();
        let pill = if self.storage_is_custom {
            settings_pill("Custom", palette.focus, rgb(palette.focus).opacity(0.13))
                .debug_selector(|| "settings-projects-dir-custom".into())
        } else {
            settings_pill("Default", palette.muted, rgb(palette.selection))
                .debug_selector(|| "settings-projects-dir-default".into())
        };
        let stats_text = if self.storage_validate_active {
            "Checking destination folder…".into()
        } else {
            match self.storage_stats {
                Some(stats) => format!(
                    "{} project{} · {} file{} · {}",
                    stats.project_count,
                    if stats.project_count == 1 { "" } else { "s" },
                    stats.file_count,
                    if stats.file_count == 1 { "" } else { "s" },
                    refract_native::projects_dir_migration::format_bytes(stats.total_bytes),
                ),
                None => "Loading directory details…".into(),
            }
        };
        let open_library = library.clone();
        let move_library = library.clone();
        let reset_library = library.clone();
        let copy_click_library = library.clone();
        let copy_key_library = library.clone();
        let copy_hover_library = library.clone();
        let tooltip_path = path_display.clone();
        settings_row().child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(settings_line().child(settings_details(
                    "Projects directory",
                    "Where Refract stores your local LaTeX projects and files.",
                    None,
                    Some(pill),
                    palette,
                )))
                .child(
                    div()
                        .id("settings-projects-dir-path")
                        .test_support()
                        .debug_selector(|| "settings-projects-dir-path".into())
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(rgb(palette.input_border))
                        .bg(rgb(palette.theme_track))
                        .px(px(10.))
                        .py(px(7.))
                        .tooltip(move |window, cx| {
                            Tooltip::new(tooltip_path.clone()).build(window, cx)
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(monospace_font())
                                .text_size(px(12.))
                                .line_height(px(16.))
                                .text_color(rgb(palette.text))
                                .child(path_display.clone()),
                        )
                        .child(
                            div()
                                .id("settings-copy-projects-dir-path")
                                .debug_selector(|| "settings-copy-projects-dir-path".into())
                                .role(gpui::Role::Button)
                                .aria_label("Copy projects directory path")
                                .track_focus(&self.storage_copy_focus)
                                .flex_none()
                                .size(px(24.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(gpui::transparent_black())
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(rgb(palette.muted))
                                .cursor_pointer()
                                .hover(|style| {
                                    style.bg(rgb(palette.hover)).text_color(rgb(palette.text))
                                })
                                .focus_visible(|style| style.border_color(rgb(palette.focus)))
                                .tooltip({
                                    let copied = self.storage_copied;
                                    move |window, cx| {
                                        Tooltip::new(if copied { "Copied" } else { "Copy path" })
                                            .build(window, cx)
                                    }
                                })
                                .child(if self.storage_copied {
                                    svg()
                                        .path("icons/check.svg")
                                        .size(px(14.))
                                        .text_color(rgb(palette.success))
                                        .into_any_element()
                                } else {
                                    svg()
                                        .path("refract/copy.svg")
                                        .size(px(14.))
                                        .text_color(rgb(if self.storage_copy_hovered {
                                            palette.text
                                        } else {
                                            palette.muted
                                        }))
                                        .into_any_element()
                                })
                                .on_hover(move |hovered, _, app| {
                                    let _ = copy_hover_library.update(app, |library, cx| {
                                        if library.settings.storage_copy_hovered != *hovered {
                                            library.settings.storage_copy_hovered = *hovered;
                                            cx.notify();
                                        }
                                    });
                                })
                                .on_click(move |_, window, app| {
                                    let _ = copy_click_library.update(app, |library, cx| {
                                        library.mark_storage_path_copied(window, cx)
                                    });
                                })
                                .on_key_down(move |event: &KeyDownEvent, window, app| {
                                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                        app.stop_propagation();
                                        let _ = copy_key_library.update(app, |library, cx| {
                                            library.mark_storage_path_copied(window, cx)
                                        });
                                    }
                                }),
                        ),
                )
                .child(
                    div()
                        .id("settings-projects-dir-stats")
                        .test_support()
                        .debug_selector(|| "settings-projects-dir-stats".into())
                        .w_full()
                        .whitespace_nowrap()
                        .text_size(px(12.))
                        .line_height(px(16.))
                        .text_color(rgb(palette.muted))
                        .child(stats_text),
                )
                .child(
                    settings_line().child(
                        reveal_control(
                            settings_controls()
                                .child(
                                    settings_button("settings-open-projects-dir", palette)
                                        .label("Open directory folder")
                                        .accessibility_label("Open projects directory folder")
                                        .track_focus(&self.storage_open_focus)
                                        .disabled(busy)
                                        .when(busy, |button| button.opacity(0.55).cursor_default())
                                        .on_click(move |_, window, app| {
                                            let _ = open_library.update(app, |library, cx| {
                                                library.open_projects_dir_folder(window, cx)
                                            });
                                        }),
                                )
                                .child(
                                    settings_button("settings-move-projects-dir", palette)
                                        .label("Move directory folder")
                                        .accessibility_label("Move projects directory folder")
                                        .track_focus(&self.storage_move_focus)
                                        .disabled(busy)
                                        .when(busy, |button| button.opacity(0.55).cursor_default())
                                        .on_click(move |_, window, app| {
                                            let _ = move_library.update(app, |library, cx| {
                                                library.choose_projects_dir(window, cx)
                                            });
                                        }),
                                )
                                .when(self.storage_is_custom, |controls| {
                                    controls.child(
                                        settings_button("settings-reset-projects-dir", palette)
                                            .label("Reset to default")
                                            .accessibility_label(
                                                "Reset projects directory to the default folder",
                                            )
                                            .track_focus(&self.storage_reset_focus)
                                            .disabled(busy)
                                            .when(busy, |button| {
                                                button.opacity(0.55).cursor_default()
                                            })
                                            .on_click(move |_, window, app| {
                                                let _ = reset_library.update(app, |library, cx| {
                                                    library
                                                        .reset_projects_dir_to_default(window, cx)
                                                });
                                            }),
                                    )
                                }),
                            scroll,
                        )
                        .ml_auto(),
                    ),
                )
                .when_some(self.storage_confirmation.clone(), |body, confirmation| {
                    body.child(reveal_control(
                        self.storage_confirmation_panel(
                            library.clone(),
                            palette,
                            app,
                            confirmation,
                        ),
                        confirmation_scroll,
                    ))
                })
                .when_some(self.storage_progress.clone(), |body, progress| {
                    body.child(self.storage_progress_panel(library.clone(), palette, progress))
                })
                .when_some(self.storage_completed.clone(), |body, completed| {
                    body.child(self.storage_completed_panel(library.clone(), palette, completed))
                })
                .when_some(self.storage_error.clone(), |body, error| {
                    let dismiss_library = library.clone();
                    body.child(
                        div()
                            .id("settings-projects-dir-error")
                            .test_support()
                            .debug_selector(|| "settings-projects-dir-error".into())
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(rgb(palette.input_border))
                            .bg(rgb(palette.warning_surface))
                            .px(px(10.))
                            .py(px(8.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.))
                                    .line_height(px(16.))
                                    .text_color(rgb(palette.warning))
                                    .child(error),
                            )
                            .child(
                                settings_button("settings-projects-dir-dismiss-error", palette)
                                    .label("Dismiss")
                                    .accessibility_label("Dismiss projects directory message")
                                    .track_focus(&self.storage_error_dismiss_focus)
                                    .on_click(move |_, _, app| {
                                        let _ = dismiss_library.update(app, |library, cx| {
                                            library.dismiss_storage_error(cx)
                                        });
                                    }),
                            ),
                    )
                }),
        )
    }

    fn storage_confirmation_panel(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        app: &gpui::App,
        confirmation: StorageConfirmation,
    ) -> impl IntoElement {
        let current = self.storage_projects_dir.display().to_string();
        let destination = confirmation.destination.display().to_string();
        let stats = confirmation.stats;
        let summary = format!(
            "{} project{} · {} file{} · {} will be moved.",
            stats.project_count,
            if stats.project_count == 1 { "" } else { "s" },
            stats.file_count,
            if stats.file_count == 1 { "" } else { "s" },
            refract_native::projects_dir_migration::format_bytes(stats.total_bytes),
        );
        let another_library = library.clone();
        let cancel_library = library.clone();
        let move_library = library.clone();
        div()
            .id("settings-projects-dir-confirmation")
            .test_support()
            .debug_selector(|| "settings-projects-dir-confirmation".into())
            .flex()
            .flex_col()
            .gap(px(8.))
            .rounded(px(8.))
            .border_1()
            .border_color(rgb(palette.input_border))
            .bg(rgb(palette.theme_track))
            .p(px(12.))
            .child(
                div()
                    .text_size(px(13.))
                    .line_height(px(18.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(palette.text))
                    .child("Move projects directory?"),
            )
            .child(storage_path_line("Current directory", &current, palette))
            .child(storage_path_line("New directory", &destination, palette))
            .child(
                div()
                    .text_size(px(12.))
                    .line_height(px(16.))
                    .text_color(rgb(palette.text))
                    .child(summary),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .line_height(px(16.))
                    .text_color(rgb(palette.muted))
                    .child(
                        "Open editors will be saved first, files will be copied and verified \
                         before switching, and nothing is removed from the old folder until \
                         verification succeeds.",
                    ),
            )
            .child(
                settings_controls()
                    .debug_selector(|| "settings-projects-dir-confirmation-actions".into())
                    .child(
                        settings_button("settings-projects-dir-choose-another", palette)
                            .label("Choose another…")
                            .accessibility_label("Choose another projects directory")
                            .track_focus(&self.storage_choose_another_focus)
                            .disabled(self.storage_move_active)
                            .on_click(move |_, window, app| {
                                let _ = another_library.update(app, |library, cx| {
                                    library.choose_another_projects_dir(window, cx)
                                });
                            }),
                    )
                    .child(
                        settings_button("settings-projects-dir-confirm-cancel", palette)
                            .label("Cancel")
                            .accessibility_label("Cancel moving projects directory")
                            .track_focus(&self.storage_confirm_cancel_focus)
                            .disabled(self.storage_move_active)
                            .on_click(move |_, _, app| {
                                let _ = cancel_library.update(app, |library, cx| {
                                    library.cancel_projects_dir_confirmation(cx)
                                });
                            }),
                    )
                    .child(
                        accent_button("settings-move-projects-dir-confirm", "Move", palette, app)
                            .accessibility_label("Move projects directory")
                            .track_focus(&self.storage_confirm_move_focus)
                            .disabled(self.storage_move_active)
                            .when(self.storage_move_active, |button| {
                                button.opacity(0.55).cursor_default()
                            })
                            .on_click(move |_, window, app| {
                                let _ = move_library.update(app, |library, cx| {
                                    library.confirm_projects_dir_move(window, cx)
                                });
                            }),
                    ),
            )
    }

    fn storage_progress_panel(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        progress: StorageProgress,
    ) -> impl IntoElement {
        let cancel_library = library.clone();
        let metrics = format!(
            "{} / {} files · {} / {}",
            progress.files_done,
            progress.files_total,
            refract_native::projects_dir_migration::format_bytes(progress.bytes_done),
            refract_native::projects_dir_migration::format_bytes(progress.bytes_total),
        );
        div()
            .id("settings-projects-dir-progress")
            .test_support()
            .debug_selector(|| "settings-projects-dir-progress".into())
            .flex()
            .flex_col()
            .gap(px(8.))
            .rounded(px(8.))
            .border_1()
            .border_color(rgb(palette.input_border))
            .bg(rgb(palette.theme_track))
            .p(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.5))
                            .line_height(px(17.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(palette.text))
                            .child(progress.phase.label()),
                    )
                    .child(
                        settings_button("settings-projects-dir-move-cancel", palette)
                            .label("Cancel")
                            .accessibility_label("Cancel moving projects directory")
                            .track_focus(&self.storage_move_cancel_focus)
                            .on_click(move |_, _, app| {
                                let _ = cancel_library.update(app, |library, cx| {
                                    library.cancel_projects_dir_move();
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .child(settings_progress(progress.percent, palette))
            .when_some(progress.display_file.clone(), |panel, file| {
                panel.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .truncate()
                        .font_family(monospace_font())
                        .text_size(px(11.5))
                        .line_height(px(15.))
                        .text_color(rgb(palette.muted))
                        .child(file),
                )
            })
            .child(
                div()
                    .w_full()
                    .whitespace_nowrap()
                    .text_size(px(12.))
                    .line_height(px(16.))
                    .text_color(rgb(palette.muted))
                    .child(metrics),
            )
    }

    fn storage_completed_panel(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        completed: StorageCompleted,
    ) -> impl IntoElement {
        let open_library = library.clone();
        let done_library = library.clone();
        let summary = format!(
            "Moved {} project{} · {} file{} · {}",
            completed.stats.project_count,
            if completed.stats.project_count == 1 {
                ""
            } else {
                "s"
            },
            completed.stats.file_count,
            if completed.stats.file_count == 1 {
                ""
            } else {
                "s"
            },
            refract_native::projects_dir_migration::format_bytes(completed.stats.total_bytes),
        );
        let destination_display = completed.destination.display().to_string();
        div()
            .id("settings-projects-dir-completed")
            .test_support()
            .debug_selector(|| "settings-projects-dir-completed".into())
            .flex()
            .flex_col()
            .gap(px(8.))
            .rounded(px(8.))
            .border_1()
            .border_color(rgb(palette.input_border))
            .bg(rgb(palette.success_surface))
            .p(px(12.))
            .child(
                div()
                    .text_size(px(13.))
                    .line_height(px(18.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(palette.success))
                    .child("Directory moved successfully"),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .line_height(px(16.))
                    .text_color(rgb(palette.text))
                    .child(summary),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .truncate()
                    .font_family(monospace_font())
                    .text_size(px(11.5))
                    .line_height(px(15.))
                    .text_color(rgb(palette.text))
                    .child(destination_display),
            )
            .when_some(completed.cleanup_warning.clone(), |panel, warning| {
                panel.child(
                    div()
                        .text_size(px(12.))
                        .line_height(px(16.))
                        .text_color(rgb(palette.warning))
                        .child(warning),
                )
            })
            .child(
                settings_controls()
                    .child(
                        settings_button("settings-open-new-projects-dir", palette)
                            .label("Open new folder")
                            .accessibility_label("Open new projects directory folder")
                            .track_focus(&self.storage_completed_open_focus)
                            .on_click(move |_, window, app| {
                                let _ = open_library.update(app, |library, cx| {
                                    library.open_projects_dir_folder(window, cx)
                                });
                            }),
                    )
                    .child(
                        settings_button("settings-projects-dir-done", palette)
                            .label("Done")
                            .accessibility_label("Dismiss projects directory moved confirmation")
                            .track_focus(&self.storage_completed_done_focus)
                            .on_click(move |_, _, app| {
                                let _ = done_library.update(app, |library, cx| {
                                    library.dismiss_storage_completed(cx)
                                });
                            }),
                    ),
            )
    }

    fn appearance_row(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        app: &gpui::App,
        scroll: Option<ScrollHandle>,
    ) -> impl IntoElement {
        let preference = self.theme_preference;
        let subtitle = theme_subtitle(preference, Theme::global(app).mode.is_dark());
        let now = app.background_executor().now();
        let reduce_motion = app.reduce_motion();
        let thumb_offset = self
            .theme_thumb_slide
            .map_or(preference.index() as f32, |slide| {
                slide.offset_at(now, reduce_motion)
            });
        let segments: Vec<_> = THEME_PREFERENCES
            .iter()
            .enumerate()
            .map(|(index, segment)| {
                let segment = *segment;
                let selected = segment == preference;
                let focus = self.theme_focuses[index].clone();
                let color = if selected || self.theme_hovered == Some(segment) {
                    palette.text
                } else {
                    palette.muted
                };
                let click_library = library.clone();
                let key_library = library.clone();
                let hover_library = library.clone();
                let key_focuses = self.theme_focuses.clone();
                div()
                    .id(theme_segment_id(segment))
                    .debug_selector(move || theme_segment_id(segment).into())
                    .role(gpui::Role::RadioButton)
                    .aria_label(segment.label())
                    .aria_toggled(selected.into())
                    // The selected segment's handle is the roving tab
                    // stop (maintained on SettingsView); the element-level
                    // tab_stop would be overridden by the handle's flag.
                    .track_focus(&focus)
                    .flex_none()
                    .w(THEME_SEGMENT_WIDTH)
                    .h(THEME_SEGMENT_HEIGHT)
                    .rounded(px(5.))
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_color(rgb(color))
                    .focus_visible(move |style| style.border_color(rgb(palette.focus)))
                    .tooltip(move |window, cx| Tooltip::new(segment.label()).build(window, cx))
                    .child(
                        svg()
                            .path(theme_icon(segment))
                            .size(px(15.))
                            .text_color(rgb(color)),
                    )
                    .on_hover(move |hovered, _, app| {
                        let _ = hover_library.update(app, |library, cx| {
                            // Adjacent segments: a leave from the previous
                            // segment can arrive after the next segment's
                            // enter, so only clear when leaving the segment
                            // that is actually marked hovered.
                            let next = if *hovered {
                                Some(segment)
                            } else if library.settings.theme_hovered == Some(segment) {
                                None
                            } else {
                                library.settings.theme_hovered
                            };
                            if library.settings.theme_hovered != next {
                                library.settings.theme_hovered = next;
                                cx.notify();
                            }
                        });
                    })
                    .on_click(move |_, window, app| {
                        let _ = click_library.update(app, |library, cx| {
                            library.change_theme_preference(segment, window, cx);
                        });
                    })
                    .on_key_down(move |event: &KeyDownEvent, window, app| {
                        let modifiers = event.keystroke.modifiers;
                        if modifiers.control
                            || modifiers.alt
                            || modifiers.platform
                            || modifiers.shift
                        {
                            return;
                        }
                        // Enter/Space select through the track's
                        // ActivateThemeSegment action (see `init`):
                        // the dialog's Confirm action dispatches
                        // before this bubble-phase handler and would
                        // otherwise close Settings on Enter.
                        let target = match event.keystroke.key.as_str() {
                            "right" | "down" => Some(segment.shifted(true)),
                            "left" | "up" => Some(segment.shifted(false)),
                            "home" => Some(ThemePreference::Light),
                            "end" => Some(ThemePreference::System),
                            _ => None,
                        };
                        let Some(target) = target else {
                            return;
                        };
                        app.stop_propagation();
                        window.prevent_default();
                        window.focus(&key_focuses[target.index()], app);
                        let _ = key_library.update(app, |library, cx| {
                            library.change_theme_preference(target, window, cx);
                        });
                    })
            })
            .collect();
        // The thumb's drop shadow fades in with the light palette
        // (thumb fill 0xffffff) instead of snapping with the theme mode;
        // in dark mode the alpha is small enough to disappear.
        let thumb_shadow_alpha = ((palette.theme_thumb >> 16) & 0xff) as f32 / 255. * 0.22;
        let thumb = div()
            .debug_selector(|| "settings-theme-thumb".into())
            .absolute()
            .left(THEME_TRACK_PADDING + THEME_SEGMENT_WIDTH * thumb_offset)
            // Vertically centered in the track's content box, matching
            // where the segments themselves sit.
            .top(
                THEME_TRACK_PADDING
                    + (THEME_TRACK_HEIGHT
                        - THEME_SEGMENT_HEIGHT
                        - THEME_TRACK_PADDING * 2.
                        - px(2.))
                        / 2.,
            )
            .w(THEME_SEGMENT_WIDTH)
            .h(THEME_SEGMENT_HEIGHT)
            .rounded(px(5.))
            .bg(rgb(palette.theme_thumb))
            .border_1()
            .border_color(rgb(palette.theme_thumb_border))
            .shadow(vec![BoxShadow {
                color: gpui::Hsla::from(rgb(0x000000)).opacity(thumb_shadow_alpha),
                offset: point(px(0.), px(1.)),
                blur_radius: px(2.),
                spread_radius: px(0.),
                inset: false,
            }]);
        let theme_action_library = library.clone();
        let theme_action_focuses = self.theme_focuses.clone();
        settings_row().child(
            settings_line()
                .child(settings_details("Theme", subtitle, None, None, palette))
                .child(
                    reveal_control(
                        div()
                            .id("settings-theme")
                            .debug_selector(|| "settings-theme".into())
                            .key_context("RefractSettingsTheme")
                            .role(gpui::Role::RadioGroup)
                            .aria_label("Theme")
                            .on_action(move |_: &ActivateThemeSegment, window, cx| {
                                let Some(index) = theme_action_focuses
                                    .iter()
                                    .position(|focus| focus.is_focused(window))
                                else {
                                    return;
                                };
                                cx.stop_propagation();
                                let preference = THEME_PREFERENCES[index];
                                let _ = theme_action_library.update(cx, |library, cx| {
                                    library.change_theme_preference(preference, window, cx);
                                });
                            })
                            .relative()
                            .flex_none()
                            .h(THEME_TRACK_HEIGHT)
                            .px(THEME_TRACK_PADDING)
                            .py(THEME_TRACK_PADDING)
                            .rounded(px(8.))
                            .border_1()
                            .border_color(rgb(palette.input_border))
                            .bg(rgb(palette.theme_track))
                            .flex()
                            .items_center()
                            .child(thumb)
                            .children(segments),
                        scroll,
                    )
                    .ml_auto(),
                ),
        )
    }

    fn top_bar_row(&self, library: WeakEntity<Library>, palette: Palette) -> impl IntoElement {
        let enabled = self.auto_hide_top_bar;
        settings_row().child(
            settings_line()
                .child(settings_details(
                    "Auto-hide top bar",
                    "Move the pointer to the top of the window to show tabs and window controls.",
                    None,
                    None,
                    palette,
                ))
                .child(
                    div()
                        .ml_auto()
                        .track_focus(&self.top_bar_focus)
                        .debug_selector(|| "settings-auto-hide-top-bar".into())
                        .child(
                            gpui_component::switch::Switch::new("auto-hide-top-bar")
                                .checked(enabled)
                                .accessibility_label("Auto-hide top bar")
                                .on_change(move |&checked, window, app| {
                                    let _ = library.update(app, |library, cx| {
                                        library.settings.auto_hide_top_bar = checked;
                                        library.set_auto_hide_top_bar(checked, window, cx);
                                        cx.notify();
                                    });
                                }),
                        ),
                ),
        )
    }

    fn stats_row(&self, library: WeakEntity<Library>, palette: Palette) -> impl IntoElement {
        let enabled = self.pdf_stats;
        settings_row().child(
            settings_line()
                .child(settings_details(
                    "Stats for nerds",
                    "Show render times, memory use and page details over the PDF preview.",
                    None,
                    None,
                    palette,
                ))
                .child(
                    div()
                        .ml_auto()
                        .track_focus(&self.stats_focus)
                        .debug_selector(|| "settings-pdf-stats".into())
                        .child(
                            gpui_component::switch::Switch::new("pdf-stats")
                                .checked(enabled)
                                .accessibility_label("Stats for nerds")
                                .on_change(move |&checked, window, app| {
                                    let _ = library.update(app, |library, cx| {
                                        library.settings.pdf_stats = checked;
                                        library.set_pdf_stats(checked, window, cx);
                                        cx.notify();
                                    });
                                }),
                        ),
                ),
        )
    }

    fn startup_row(&self, palette: Palette, scroll: Option<ScrollHandle>) -> impl IntoElement {
        settings_row().child(
            settings_line()
                .child(settings_details(
                    "On startup",
                    "Reopen the previous session, or start fresh with no tabs open.",
                    None,
                    None,
                    palette,
                ))
                .child(
                    reveal_control(
                        settings_select(
                            "settings-startup-behavior",
                            "On startup",
                            &self.startup_select,
                            palette,
                            px(180.),
                            false,
                        ),
                        scroll,
                    )
                    .ml_auto(),
                ),
        )
    }

    fn update_version_row(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        app: &gpui::App,
        scroll: Option<ScrollHandle>,
    ) -> impl IntoElement {
        let status = if self.downloading.is_some() {
            Some("Downloading")
        } else {
            self.restart_visible.then_some("Update ready")
        };
        let version = settings_details(
            format!("Version {}", self.install_version),
            self.status.clone(),
            None,
            status.map(|label| {
                settings_pill(label, palette.focus, rgb(palette.focus).opacity(0.13))
                    .debug_selector(|| "settings-update-status".into())
            }),
            palette,
        )
        .debug_selector(|| "settings-installed-version".into());
        let check = library.clone();
        let check_button = settings_button("check-updates", palette)
            .label("Check for updates")
            .track_focus(&self.check_focus)
            .disabled(!self.check_available)
            .when(!self.check_available, |button| {
                button.opacity(0.55).cursor_default()
            })
            .on_click(move |_, window, app| {
                let _ = check.update(app, |library, cx| library.check_updates(window, cx));
            });
        let row = settings_row().debug_selector(|| "settings-version-row".into());
        let row = if self.restart_visible {
            let restart_button = update_button("restart-update", palette, app)
                .track_focus(&self.restart_focus)
                .disabled(!self.restart_available)
                .when(!self.restart_available, |button| {
                    button.opacity(0.45).cursor_default()
                })
                .on_click(move |_, window, app| {
                    let _ =
                        library.update(app, |library, cx| library.restart_for_update(window, cx));
                });
            row.child(version).child(reveal_control(
                settings_controls()
                    .debug_selector(|| "settings-update-actions".into())
                    .w_full()
                    .mt(px(10.))
                    .child(check_button)
                    .child(restart_button),
                scroll,
            ))
        } else {
            row.child(
                settings_line()
                    .child(version)
                    .child(reveal_control(check_button, scroll).ml_auto()),
            )
        };
        row.when(self.downloading.is_some() || self.error.is_some(), |row| {
            row.child(
                settings_feedback(palette)
                    .when_some(self.downloading, |feedback, percent| {
                        feedback.child(
                            settings_progress(percent, palette)
                                .debug_selector(|| "settings-update-progress".into()),
                        )
                    })
                    .when_some(self.error.clone(), |feedback, error| {
                        feedback.child(div().text_color(rgb(palette.warning)).child(error))
                    }),
            )
        })
    }
}

fn storage_path_line(label: &'static str, path: &str, palette: Palette) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .text_size(px(11.))
                .line_height(px(15.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(palette.muted))
                .child(label),
        )
        .child(
            div()
                .font_family(monospace_font())
                .text_size(px(12.))
                .line_height(px(16.))
                .text_color(rgb(palette.text))
                .child(path.to_owned()),
        )
}
