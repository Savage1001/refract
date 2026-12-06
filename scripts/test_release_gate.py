#!/usr/bin/env python3
"""Offline harness for release_gate.py (RF-037).

Fake check-run and release payloads only: green passes; pending, failing,
and missing checks fail closed; a tag/VERSION mismatch fails; the previous
fixture resolves to the latest stable release below the current version.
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
    REQUIRED_JOB_WORKFLOWS,
    REQUIRED_RELEASE_CHECKS,
    ReleaseGateError,
    evaluate_check_runs,
    select_previous_release,
    resolve_ref,
    verify_tag_matches_version,
)


def run(
    name, conclusion="success", status="completed", run_id=1, details=None,
    started="2026-12-05T00:00:00Z", app_slug="github-actions",
    workflow_path=None, run_attempt=1, run_created_at=None, head_sha=None,
    workflow_event="push", head_branch="main", workflow_run_id=1111,
    run_status="completed", run_conclusion="success",
):
    payload = {
        "id": run_id,
        "name": name,
        "status": status,
        "conclusion": conclusion,
        "started_at": started,
        "app": {"slug": app_slug},
        "_workflow_path": workflow_path
        or REQUIRED_JOB_WORKFLOWS.get(name, ".github/workflows/release-installers.yml"),
        "_run_attempt": run_attempt,
        "_run_created_at": run_created_at or started or "",
        "_head_sha": head_sha or "a" * 40,
        "_workflow_event": workflow_event,
        "_head_branch": head_branch,
        "_workflow_run_id": workflow_run_id,
        "_run_status": run_status,
        "_run_conclusion": run_conclusion,
    }
    if details:
        payload["details_url"] = details
    return payload


def payload(*runs):
    return {"total_count": len(runs), "check_runs": list(runs)}


def suite(**overrides):
    """A full required-suite payload; overrides map check name -> run kwargs."""
    runs = []
    for index, name in enumerate(REQUIRED_RELEASE_CHECKS):
        kwargs = overrides.get(name, {})
        # The Linux account job only runs on pull requests; on main it is
        # present but skipped, which the gate accepts.
        kwargs.setdefault("conclusion", "skipped" if name == "account" else "success")
        runs.append(run(name, run_id=index + 1, **kwargs))
    return payload(*runs)


def merged(payloads):
    runs = []
    for item in payloads:
        runs.extend(item["check_runs"])
    return {"total_count": len(runs), "check_runs": runs}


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


class CheckRunGateTests(unittest.TestCase):
    def test_full_required_suite_passes(self):
        result = evaluate_check_runs(suite())
        self.assertTrue(result["ok"], result["problems"])
        self.assertEqual(result["checked"], len(REQUIRED_RELEASE_CHECKS))

    def test_pending_required_check_fails_closed(self):
        for status in ("queued", "in_progress", "pending", "requested", "waiting"):
            result = evaluate_check_runs(suite(build={"status": status, "conclusion": None}))
            self.assertFalse(result["ok"], status)

    def test_failing_required_conclusions_fail_closed(self):
        for conclusion in ("failure", "cancelled", "timed_out", "action_required", "stale", None):
            result = evaluate_check_runs(suite(build={"conclusion": conclusion}))
            self.assertFalse(result["ok"], conclusion)

    def test_missing_checks_fail_closed(self):
        self.assertFalse(evaluate_check_runs(payload())["ok"])
        self.assertFalse(evaluate_check_runs({"check_runs": []})["ok"])
        self.assertFalse(evaluate_check_runs([])["ok"])
        # A nonempty subset is still missing the rest of the suite.
        self.assertFalse(evaluate_check_runs(payload(run("build")))["ok"])

    def test_release_dispatch_runs_do_not_satisfy_or_block(self):
        # A prior release dispatch produces prefixed reusable-workflow
        # names plus the release workflow's own "source" job.
        dispatch = payload(
            run("source", run_id=90),
            run("windows / package", run_id=91),
            run("linux / build", run_id=92),
            run("linux / install, use, and remove (Debian 12)", run_id=93),
            run("macos / Native macOS package (arm64)", run_id=94),
        )
        self.assertFalse(evaluate_check_runs(dispatch)["ok"])
        # A failed prior release dispatch must not block a retry once the
        # direct required suite on this SHA is green.
        failed_dispatch = payload(
            run("windows / package", conclusion="failure", run_id=95),
            run("source", conclusion="failure", run_id=96),
        )
        self.assertTrue(evaluate_check_runs(
            merged([suite(), failed_dispatch])
        )["ok"])

    def test_unrelated_app_or_workflow_cannot_mask_a_failure(self):
        # A newer same-named success from another app must be ignored.
        foreign = run(
            "build", run_id=500, app_slug="some-other-app",
            started="2026-12-05T03:00:00Z",
            details="https://example.invalid/checks/500",
        )
        self.assertFalse(evaluate_check_runs(
            merged([suite(build={"conclusion": "failure"}), payload(foreign)])
        )["ok"])
        # A newer same-named success from the wrong Actions workflow too.
        wrong_workflow = run(
            "build", run_id=501,
            workflow_path=".github/workflows/native-windows.yml",
            started="2026-12-05T03:00:00Z",
            details="https://github.com/o/r/actions/runs/4242/job/501",
        )
        self.assertFalse(evaluate_check_runs(
            merged([suite(build={"conclusion": "failure"}), payload(wrong_workflow)])
        )["ok"])

    def test_all_skipped_suite_fails(self):
        skipped = {
            name: {"conclusion": "skipped"} for name in REQUIRED_RELEASE_CHECKS
        }
        self.assertFalse(evaluate_check_runs(suite(**skipped))["ok"])
        # Neutral does not satisfy a mandatory job either.
        self.assertFalse(evaluate_check_runs(
            suite(build={"conclusion": "neutral"})
        )["ok"])
        # Nor does neutral satisfy the skippable account job.
        self.assertFalse(evaluate_check_runs(
            suite(account={"conclusion": "neutral"})
        )["ok"])

    def test_newer_queued_attempt_fails_closed(self):
        # Same workflow run (1111), attempt 2 queued: the older attempt-1
        # success in the suite must not be inherited.
        queued = run(
            "build", status="queued", conclusion=None, run_id=900,
            started=None, run_attempt=2, run_status="queued",
            run_conclusion=None, workflow_run_id=1111,
            run_created_at="2026-12-05T00:00:00Z",
            details="https://github.com/o/r/actions/runs/1111/job/900",
        )
        self.assertFalse(evaluate_check_runs(
            merged([suite(), payload(queued)])
        )["ok"])

    def test_newer_run_attempt1_beats_older_run_attempt3(self):
        # Attempt numbers are scoped to one run: a newer run's failed
        # attempt 1 outranks an older run's successful attempt 3.
        older = run(
            "build", conclusion="success", run_id=10, run_attempt=3,
            workflow_run_id=1111, run_created_at="2026-12-05T00:00:00Z",
            started="2026-12-05T00:00:00Z",
            details="https://github.com/o/r/actions/runs/1111/job/10",
        )
        newer_failed = run(
            "build", conclusion="failure", run_id=20, run_attempt=1,
            workflow_run_id=2222, run_created_at="2026-12-05T05:00:00Z",
            started="2026-12-05T05:00:00Z",
            details="https://github.com/o/r/actions/runs/2222/job/20",
        )
        self.assertFalse(evaluate_check_runs(
            merged([suite(), payload(older, newer_failed)])
        )["ok"])

    def test_missing_run_verdict_fails_closed(self):
        import copy

        # Null run status/conclusion must not inherit green job rows.
        null_verdict = suite()
        for row in null_verdict["check_runs"]:
            row["_run_status"] = None
            row["_run_conclusion"] = None
        self.assertFalse(evaluate_check_runs(null_verdict)["ok"])
        # Neither may absent run verdict fields.
        absent_verdict = copy.deepcopy(suite())
        for row in absent_verdict["check_runs"]:
            row.pop("_run_status", None)
            row.pop("_run_conclusion", None)
        self.assertFalse(evaluate_check_runs(absent_verdict)["ok"])

    def test_skipped_run_verdict_fails_closed(self):
        skipped_run = suite()
        for row in skipped_run["check_runs"]:
            row["_run_conclusion"] = "skipped"
        self.assertFalse(evaluate_check_runs(skipped_run)["ok"])
        # Even when account (skipped-allowed per job) is the only job asked.
        account_only = payload(run(
            "account", conclusion="skipped", run_conclusion="skipped"
        ))
        self.assertFalse(evaluate_check_runs(
            account_only, required=("account",)
        )["ok"])

    def test_pull_request_suite_does_not_count(self):
        import copy

        main_suite = suite()
        # The same suite as direct main runs passes.
        self.assertTrue(evaluate_check_runs(main_suite)["ok"])
        pr_suite = copy.deepcopy(main_suite)
        for row in pr_suite["check_runs"]:
            row["_workflow_event"] = "pull_request"
            row["_head_branch"] = "feature-branch"
        self.assertFalse(evaluate_check_runs(pr_suite)["ok"])

    def test_slurped_pages_are_flattened(self):
        full = suite()["check_runs"]
        result = evaluate_check_runs([payload(*full[:5]), payload(*full[5:])])
        self.assertTrue(result["ok"], result["problems"])

    def test_current_run_is_excluded(self):
        pending_self = run(
            "build", status="in_progress", conclusion=None, run_id=99,
            started="2026-12-05T09:00:00Z",
            details="https://github.com/o/r/actions/runs/777/job/1",
        )
        result = evaluate_check_runs(
            merged([suite(), payload(pending_self)]), exclude_run_id="777"
        )
        self.assertTrue(result["ok"], result["problems"])
        # Without the exclusion that later pending attempt is the latest
        # "build" run and fails closed.
        self.assertFalse(evaluate_check_runs(
            merged([suite(), payload(pending_self)])
        )["ok"])

    def test_latest_rerun_supersedes_earlier_failure(self):
        earlier = run(
            "build", conclusion="failure", run_id=1, run_attempt=1,
            started="2026-12-05T00:00:00Z", run_created_at="2026-12-05T00:00:00Z",
        )
        later = run(
            "build", conclusion="success", run_id=2, run_attempt=2,
            started="2026-12-05T01:00:00Z", run_created_at="2026-12-05T01:00:00Z",
        )
        self.assertTrue(evaluate_check_runs(merged([suite(), payload(earlier, later)]))["ok"])
        # Attempt order, not list order, decides which attempt is latest.
        self.assertTrue(evaluate_check_runs(merged([suite(), payload(later, earlier)]))["ok"])


class FetchRequiredChecksTests(unittest.TestCase):
    SHA = "a" * 40
    RUN_IDS = {
        "native-linux-packages.yml": 4201,
        "native-macos-package.yml": 4202,
        "native-windows-package.yml": 4203,
        "native-windows.yml": 4204,
    }

    def _full_jobs(self):
        full = {}
        for name, path in REQUIRED_JOB_WORKFLOWS.items():
            full.setdefault(path.rsplit("/", 1)[1], []).append(name)
        return full

    def _fake_gh(self, jobs_by_basename_attempt, linux_attempt=1):
        run_id_to_basename = {v: k for k, v in self.RUN_IDS.items()}

        def fake(args):
            endpoint = args[1]
            match = re.search(r"/actions/workflows/([^/]+)/runs", endpoint)
            if match:
                basename = match.group(1)
                attempt = linux_attempt if basename == "native-linux-packages.yml" else 1
                return {
                    "total_count": 1,
                    "workflow_runs": [{
                        "id": self.RUN_IDS[basename],
                        "path": f".github/workflows/{basename}",
                        "head_sha": self.SHA,
                        "head_branch": "main",
                        "event": "push",
                        "status": "completed",
                        "conclusion": "success",
                        "run_attempt": attempt,
                        "created_at": "2026-12-05T00:00:00Z",
                    }],
                }
            match = re.search(r"/actions/runs/(\d+)/attempts/(\d+)/jobs", endpoint)
            if match:
                basename = run_id_to_basename[int(match.group(1))]
                names = jobs_by_basename_attempt.get(basename, {}).get(int(match.group(2)), [])
                return {
                    "total_count": len(names),
                    "jobs": [
                        {
                            "id": int(match.group(1)) * 10 + index,
                            "name": name,
                            "status": "completed",
                            "conclusion": "skipped" if name == "account" else "success",
                            "started_at": "2026-12-05T00:00:00Z",
                        }
                        for index, name in enumerate(names)
                    ],
                }
            raise AssertionError(endpoint)

        return fake

    def _evaluate_fetch(self, jobs_by_basename_attempt, linux_attempt=1):
        fake = self._fake_gh(jobs_by_basename_attempt, linux_attempt)
        with mock.patch.object(release_gate, "_run_gh", fake):
            payload = release_gate.fetch_required_checks("o/r", self.SHA)
        return payload, evaluate_check_runs(payload, expected_sha=self.SHA)

    def test_missing_job_in_attempt_fails_loudly(self):
        full = self._full_jobs()
        jobs = {base: {1: names} for base, names in full.items()}
        jobs["native-linux-packages.yml"][1] = [
            name for name in full["native-linux-packages.yml"] if name != "build"
        ]
        payload, result = self._evaluate_fetch(jobs)
        self.assertFalse(result["ok"])
        self.assertFalse(any(r["name"] == "build" for r in payload["check_runs"]))
        self.assertTrue(any("'build'" in problem for problem in result["problems"]))

    def test_empty_attempt_jobs_fail(self):
        full = self._full_jobs()
        jobs = {base: {1: names} for base, names in full.items()}
        jobs["native-linux-packages.yml"][1] = []
        _payload, result = self._evaluate_fetch(jobs)
        self.assertFalse(result["ok"])

    def test_partial_rerun_reuses_verified_earlier_attempt_same_run(self):
        full = self._full_jobs()
        linux_full = full["native-linux-packages.yml"]
        jobs = {base: {1: names} for base, names in full.items()}
        jobs["native-linux-packages.yml"] = {1: linux_full, 2: ["build"]}
        _payload, result = self._evaluate_fetch(jobs, linux_attempt=2)
        self.assertTrue(result["ok"], result["problems"])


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
