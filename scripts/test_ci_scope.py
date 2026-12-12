#!/usr/bin/env python3
"""Check representative PR and release scope decisions."""
import unittest

from ci_scope import scope


class ScopeTests(unittest.TestCase):
    def test_version_only_does_not_enable_specialized_checks(self):
        self.assertFalse(any(scope(["VERSION"]).values()))

    def test_ordinary_rust_change_does_not_enable_installer_checks(self):
        selected = scope(["native/src/project_management/archive.rs"])
        self.assertFalse(any(selected.values()))

    def test_project_store_change_runs_library_checks_only(self):
        selected = scope(["native/src/project_store.rs"])
        self.assertTrue(selected["library"])
        self.assertFalse(selected["visual"])
        self.assertFalse(selected["latex"])
        self.assertFalse(selected["tex"])
        self.assertFalse(selected["installer"])
        self.assertFalse(selected["account"])
        self.assertFalse(selected["parser"])
        self.assertFalse(selected["dependency-policy"])
        self.assertFalse(selected["notices"])
        self.assertFalse(selected["windows-lifecycle"])
        self.assertFalse(selected["macos-lifecycle"])
        self.assertFalse(selected["linux-lifecycle"])

    def test_desktop_thumbnail_change_enables_visual_checks(self):
        selected = scope(["native/src/project_thumbnails.rs"])
        self.assertTrue(selected["visual"])
        self.assertFalse(selected["linux-lifecycle"])
        self.assertFalse(selected["windows-lifecycle"])

    def test_windows_package_change_does_not_expand_other_lifecycles(self):
        selected = scope(["scripts/native-windows/installer.nsi"])
        self.assertTrue(selected["windows-lifecycle"])
        self.assertTrue(selected["tex"])
        self.assertFalse(selected["linux-lifecycle"])
        self.assertFalse(selected["macos-lifecycle"])

    def test_updater_change_enables_lifecycle_checks(self):
        selected = scope(["native/src/updates/desktop.rs"])
        self.assertTrue(selected["windows-lifecycle"])
        self.assertTrue(selected["macos-lifecycle"])
        self.assertTrue(selected["linux-lifecycle"])
        self.assertFalse(selected["visual"])

    def test_account_change_enables_credential_tests(self):
        selected = scope(["native/src/codex_account/unix_storage.rs"])
        self.assertTrue(selected["account"])
        self.assertFalse(selected["visual"])
        self.assertFalse(selected["windows-lifecycle"])

    def test_codex_connection_changes_run_credential_isolation(self):
        selected = scope(["native/src/codex_connection.rs"])
        self.assertTrue(selected["account"])
        self.assertTrue(selected["installer"])

    def test_shared_https_client_changes_run_installer_checks(self):
        selected = scope(["native/src/http_client.rs"])
        self.assertTrue(selected["tex"])
        self.assertTrue(selected["installer"])
        self.assertTrue(selected["account"])
        self.assertTrue(selected["windows-lifecycle"])
        self.assertTrue(selected["macos-lifecycle"])
        self.assertTrue(selected["linux-lifecycle"])

    def test_installer_crate_change_enables_installer_checks(self):
        selected = scope(["native/crates/refract-installer/src/managed_tex.rs"])
        self.assertTrue(selected["tex"])
        self.assertTrue(selected["installer"])
        self.assertTrue(selected["windows-lifecycle"])
        self.assertTrue(selected["macos-lifecycle"])
        self.assertTrue(selected["linux-lifecycle"])
        self.assertFalse(selected["visual"])
        self.assertFalse(selected["account"])

    def test_parser_and_supply_chain_checks_have_separate_inputs(self):
        selected = scope(["native/latex-syntax/generated/parser.c"])
        self.assertTrue(selected["parser"])
        self.assertTrue(selected["latex"])
        self.assertFalse(selected["dependency-policy"])
        self.assertFalse(selected["notices"])

        selected = scope(["native/Cargo.lock"])
        self.assertTrue(selected["dependency-policy"])
        self.assertTrue(selected["notices"])
        self.assertFalse(selected["parser"])
        self.assertTrue(selected["windows-lifecycle"])

    def test_latex_crate_source_and_build_script_enable_crate_checks(self):
        for file in ("src/lib.rs", "build.rs"):
            with self.subTest(file=file):
                selected = scope([f"native/crates/refract-latex-syntax/{file}"])
                self.assertTrue(selected["latex"])
                self.assertFalse(selected["parser"])

    def test_palette_project_navigation_and_catalogs_enable_captures(self):
        for file in (
            "palette.rs", "project_view_transition.rs", "project_tab_strip.rs",
            "project_tab_strip/drag_view.rs", "project_tab_search.rs",
            "keybinds_catalog.rs", "project_tabs.rs", "project_tabs/draft_tests.rs",
        ):
            with self.subTest(file=file):
                self.assertTrue(scope([f"native/src/{file}"])["visual"])

    def test_full_mode_covers_all_checks(self):
        self.assertTrue(all(scope([], full=True).values()))


if __name__ == "__main__":
    unittest.main()
