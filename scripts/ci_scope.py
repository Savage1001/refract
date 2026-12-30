#!/usr/bin/env python3
"""Select native CI checks from a NUL-delimited Git diff."""
from fnmatch import fnmatchcase
from pathlib import Path
import sys


GRAPH = (
    "native/Cargo.toml", "native/*/Cargo.toml", "native/Cargo.lock", "rust-toolchain.toml",
)
SHARED = (
    *GRAPH, "native/build.rs", "native/src/lib.rs", ".cargo/*", "native/.cargo/*",
)
PROJECT_STORE = ("native/src/project_store.rs", "native/src/project_store/*")
LATEX = (
    "native/latex-syntax/*", "native/crates/refract-latex-syntax/*",
    "native/src/latex_syntax.rs",
)
TEX = (
    "native/src/http_client.rs", "native/src/file_hash.rs", "native/src/process_output.rs",
    "native/src/tex.rs", "native/src/tex/*",
    "native/crates/refract-installer/*",
    "test/fixtures/parity-document.tex",
)
UPDATER = ("native/src/preferences.rs", "native/src/updates.rs", "native/src/updates/*", "native/src/instance.rs")
ACCOUNT = (
    "native/src/codex_account.rs", "native/src/codex_account/*",
    "native/src/managed_codex.rs", "native/src/managed_codex/*",
    "native/src/assistant_*", "native/src/codex_connection.rs",
    "native/src/http_client.rs", "native/src/process_output.rs", "native/src/profile_path.rs",
)
VISUAL = (
    "native/src/source_writes.rs", "native/src/test_support.rs", "native/src/preferences.rs",
    "native/src/main.rs", "native/src/*view.rs", "native/src/*view/*",
    "native/src/*_layout*", "native/src/*_motion*", "native/src/pdf_*",
    "native/src/editor_*", "native/src/conversation*",
    "native/src/assistant_preferences.rs", "native/src/assistant_launch.rs", "native/src/*theme*", "native/src/*font*",
    "native/src/*thumbnail*", "native/src/window_chrome.rs",
    "native/src/palette.rs", "native/src/project_view_transition.rs",
    "native/src/project_tab_strip.rs", "native/src/project_tab_strip/*",
    "native/src/project_tab_search.rs", "native/src/keybinds_catalog.rs",
    "native/src/project_tabs.rs", "native/src/project_tabs/*",
    "native/src/macos_capture.rs", "native/fonts/*", "native/examples/*",
    "resources/*", "scripts/capture-native-windows.ps1",
    "scripts/verify-windows-accessibility.ps1", "test/fixtures/parity-*",
    "test/fixtures/native-picker-providers.py",
)
PACKAGE = (
    "native/src/main.rs", "native/licenses/*", "scripts/release_gate.py",
    ".github/workflows/release-installers.yml", "LICENSE",
    "resources/fonts/Inter-OFL.txt",
)


def scope(paths, full=False):
    paths = tuple(paths)

    def changed(*patterns):
        return any(fnmatchcase(path, pattern) for path in paths for pattern in patterns)

    shared = changed(*SHARED)
    desktop = full or shared or changed(
        ".github/workflows/native-windows.yml", "scripts/ci_scope.py",
    )
    package = full or shared or changed(*PACKAGE, *TEX, *UPDATER)
    visual = desktop or changed(*VISUAL)
    policy = full or changed(".github/workflows/supply-chain.yml", "scripts/ci_scope.py")
    graph = changed(*GRAPH)
    return {
        "visual": visual,
        "library": desktop or changed("native/src/legacy_profile*", *PROJECT_STORE, *LATEX),
        "latex": desktop or changed(*LATEX),
        "tex": desktop or changed(*TEX, "scripts/native-windows/*", "resources/bloodtex/*"),
        "installer": desktop or changed(*TEX, *UPDATER, *ACCOUNT, "native/src/pdf_*"),
        "account": desktop or changed(*ACCOUNT),
        "dependency-policy": policy or graph or changed("native/deny.toml"),
        "notices": policy or graph or changed(
            "native/about.toml", "native/about.hbs",
            "native/licenses/THIRD-PARTY-NOTICES.txt",
        ),
        "parser": policy or changed(
            "native/latex-syntax/grammar.json", "native/latex-syntax/generated/*",
        ),
        "windows-lifecycle": package or changed(
            "scripts/native-windows/*", ".github/workflows/native-windows-package.yml",
            "resources/logo.ico", "resources/bloodtex/*", "native/Refract.rc",
        ),
        "macos-lifecycle": package or changed(
            "scripts/native-macos/*", ".github/workflows/native-macos-package.yml",
            "resources/logo.png",
        ),
        "linux-lifecycle": package or changed(
            "scripts/native-linux/*", ".github/workflows/native-linux-packages.yml",
            "resources/logo.png",
        ),
    }


if __name__ == "__main__":
    paths = Path(sys.argv[1]).read_bytes().decode("utf-8", errors="surrogateescape").split("\0")
    for name, enabled in scope(paths, full="--full" in sys.argv[2:]).items():
        print(f"{name}={str(enabled).lower()}")
