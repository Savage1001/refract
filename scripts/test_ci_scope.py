#!/usr/bin/env python3
"""Check representative PR and release scope decisions."""
import unittest

from ci_scope import scope


class ScopeTests(unittest.TestCase):
    def test_changed_path_selects_only_its_checks(self):
        lifecycle = {"windows-lifecycle", "macos-lifecycle", "linux-lifecycle"}
        installer = lifecycle | {"tex", "installer"}
        cases = {
            "VERSION": set(),
            "native/src/project_management/archive.rs": set(),
            "native/src/project_store.rs": {"library"},
            "native/src/project_thumbnails.rs": {"visual"},
            "scripts/native-windows/installer.nsi": {"tex", "windows-lifecycle"},
            "resources/bloodtex/bloodtex-refract.exe": {"tex", "visual", "windows-lifecycle"},
            "native/src/updates/desktop.rs": lifecycle | {"installer"},
            "native/src/preferences.rs": lifecycle | {"visual", "installer"},
            "native/src/codex_account/unix_storage.rs": {"account", "installer"},
            "native/src/codex_connection.rs": {"account", "installer"},
            "native/src/http_client.rs": installer | {"account"},
            "native/src/process_output.rs": installer | {"account"},
            "native/src/file_hash.rs": installer,
            "native/crates/refract-installer/src/managed_tex.rs": installer,
            "native/latex-syntax/generated/parser.c": {"parser", "latex", "library"},
            "native/crates/refract-latex-syntax/src/lib.rs": {"latex", "library"},
            "native/crates/refract-latex-syntax/build.rs": {"latex", "library"},
            "native/Cargo.lock": lifecycle | {
                "visual", "library", "latex", "tex", "installer", "account",
                "dependency-policy", "notices",
            },
        }
        for path, expected in cases.items():
            with self.subTest(path=path):
                enabled = {key for key, selected in scope([path]).items() if selected}
                self.assertEqual(enabled, expected)

    def test_desktop_changes_enable_captures(self):
        for file in (
            "palette.rs", "project_view_transition.rs", "project_tab_strip.rs",
            "project_tab_strip/drag_view.rs", "project_tab_search.rs", "source_writes.rs",
            "keybinds_catalog.rs", "project_tabs.rs", "project_tabs/draft_tests.rs",
            "settings_view/dialog.rs", "test_support.rs",
        ):
            with self.subTest(file=file):
                self.assertTrue(scope([f"native/src/{file}"])["visual"])

    def test_full_mode_covers_all_checks(self):
        self.assertTrue(all(scope([], full=True).values()))


if __name__ == "__main__":
    unittest.main()
