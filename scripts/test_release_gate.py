#!/usr/bin/env python3
"""Offline harness for release_gate.py (RF-037).

Fake GitHub release and ref payloads cover tag/VERSION alignment and
selection of the latest stable installer fixture below the current version.
Run with: python3 scripts/test_release_gate.py
"""
import re
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import release_gate

from release_gate import (  # noqa: E402
    ReleaseGateError,
    select_previous_release,
    resolve_ref,
    verify_tag_matches_version,
)


def release(tag, prerelease=False, draft=False, assets=()):
    return {
        "tag_name": tag,
        "prerelease": prerelease,
        "draft": draft,
        "assets": [
            {"name": name, "digest": f"sha256:{digest}"} for name, digest in assets
        ],
    }


DIGEST_A = "a" * 64
DIGEST_B = "b" * 64


class TagVersionTests(unittest.TestCase):
    def test_matching_tags_pass(self):
        self.assertEqual(verify_tag_matches_version("v0.4.0", "0.4.0\n"), "0.4.0")
        self.assertEqual(
            verify_tag_matches_version("v0.3.5-pre-release-26", "0.3.5-pre-release-26"),
            "0.3.5-pre-release-26",
        )

    def test_mismatched_tags_fail(self):
        for tag, version in (
            ("v0.4.0", "0.4.1"),
            ("v0.3.5-pre-release-25", "0.3.5-pre-release-26"),
            ("v0.3.5", "0.3.5-pre-release-26"),
            ("main", "0.4.0"),
            ("v0.4", "0.4.0"),
        ):
            with self.assertRaises(ReleaseGateError, msg=(tag, version)):
                verify_tag_matches_version(tag, version)


class PreviousReleaseTests(unittest.TestCase):
    def setUp(self):
        self.releases = [
            release("v0.4.0", assets=[("Refract-Setup-0.4.0.exe", DIGEST_B)]),
            release("v0.3.5-pre-release-26", prerelease=True,
                    assets=[("Refract-Setup-0.3.5-pre-release-26.exe", DIGEST_B)]),
            release("v0.3.4", assets=[("Refract-Setup-0.3.4.exe", DIGEST_A)]),
            release("v0.3.3", assets=[("Refract-Setup-0.3.3.exe", DIGEST_B)]),
            release("v0.9.9", draft=True, assets=[("Refract-Setup-0.9.9.exe", DIGEST_B)]),
        ]

    def test_latest_stable_below_current_wins(self):
        selected = select_previous_release(
            self.releases, "0.4.0", ("Refract-Setup-{version}.exe",)
        )
        self.assertEqual(selected["version"], "0.3.4")
        self.assertEqual(selected["tag"], "v0.3.4")
        self.assertEqual(
            selected["assets"], {"Refract-Setup-0.3.4.exe": DIGEST_A}
        )

    def test_gh_cli_shape_and_prerelease_current(self):
        releases = [
            {"tagName": "v0.3.5-pre-release-26", "isPrerelease": True, "isDraft": False},
            {"tagName": "v0.3.4", "isPrerelease": False, "isDraft": False,
             "assets": [{"name": "Refract-0.3.4-linux-amd64.deb", "digest": f"sha256:{DIGEST_A}"}]},
        ]
        selected = select_previous_release(
            releases, "0.3.5-pre-release-27", ("Refract-{version}-linux-amd64.deb",)
        )
        self.assertEqual(selected["version"], "0.3.4")

    def test_no_previous_release_fails_loudly(self):
        with self.assertRaises(ReleaseGateError):
            select_previous_release(self.releases, "0.3.3")
        with self.assertRaises(ReleaseGateError):
            select_previous_release([], "0.4.0")

    @mock.patch("release_gate._run_gh")
    def test_previous_release_can_come_from_an_earlier_page(self, run_gh):
        run_gh.return_value = [
            [release("v0.4.0-pre-release-3", prerelease=True)],
            [release("v0.3.4", assets=[("Refract-Setup-0.3.4.exe", DIGEST_A)])],
        ]
        selected = release_gate.fetch_previous_release(
            "owner/repo", "0.4.0", ("Refract-Setup-{version}.exe",)
        )
        self.assertEqual(selected["assets"], {"Refract-Setup-0.3.4.exe": DIGEST_A})
        run_gh.assert_called_once_with(
            ["api", "--paginate", "--slurp", "repos/owner/repo/releases?per_page=100"]
        )

    def test_missing_asset_fails_instead_of_substituting(self):
        releases = [
            release("v0.3.4"),  # no assets at all in this fake
            release("v0.3.3", assets=[("Refract-Setup-0.3.3.exe", DIGEST_B)]),
        ]
        with self.assertRaises(ReleaseGateError):
            select_previous_release(releases, "0.4.0", ("Refract-Setup-{version}.exe",))

    def test_missing_digest_fails(self):
        broken = release("v0.3.4", assets=[("Refract-Setup-0.3.4.exe", DIGEST_A)])
        broken["assets"][0]["digest"] = None
        with self.assertRaises(ReleaseGateError):
            select_previous_release([broken], "0.4.0", ("Refract-Setup-{version}.exe",))


class ReleaseRefTests(unittest.TestCase):
    def test_current_main_sha_passes(self):
        sha = "a" * 40
        self.assertEqual(resolve_ref(sha, sha, "0.4.0", "owner/repo"), (sha, "0.4.0", "main"))

    @mock.patch("release_gate.resolve_tag_to_sha")
    def test_matching_tag_must_point_to_current_main(self, resolve_tag):
        main_sha = "a" * 40
        version = "0.4.0-pre-release-1"
        tag = f"v{version}"
        resolve_tag.return_value = main_sha
        self.assertEqual(
            resolve_ref(tag, main_sha, version, "owner/repo"), (main_sha, version, "tag")
        )
        resolve_tag.return_value = "b" * 40
        with self.assertRaisesRegex(ReleaseGateError, "current main HEAD"):
            resolve_ref(tag, main_sha, version, "owner/repo")

    @mock.patch("release_gate.resolve_tag_to_sha")
    def test_mismatched_tag_is_rejected_before_the_lookup(self, resolve_tag):
        with self.assertRaisesRegex(ReleaseGateError, "does not match"):
            resolve_ref("v0.3.4", "a" * 40, "0.4.0", "owner/repo")
        resolve_tag.assert_not_called()


if __name__ == "__main__":
    unittest.main(verbosity=2)
