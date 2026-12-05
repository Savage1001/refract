#!/usr/bin/env python3
"""Release trust-chain helpers (RF-037).

Stdlib-only so the same logic runs on a Linux release runner, is imported by
``scripts/native-windows/verify.py`` on Windows, and is unit-tested locally
with fake API payloads (``scripts/test_release_gate.py``).

Rules implemented here:

* A release may be built only from the current ``main`` HEAD SHA or from a
  release tag whose version equals the ``VERSION`` file at that tag and
  whose commit is reachable from that main HEAD.  A ``-pre-release-N``
  suffix is part of the version on both sides.
* That commit must have the explicitly required CI suite (see
  ``REQUIRED_RELEASE_CHECKS``) run on the exact SHA by the direct
  workflows on ``main``: the newest push/dispatch run per workflow, its
  current attempt completed successfully, and every required job in that
  attempt concluded ``success`` (only the PR-only ``account`` job may be
  ``skipped``).  Pending, failing, unknown, or missing jobs fail closed.
  Pull-request runs and runs from release dispatches never satisfy the
  gate.  A ``VERSION`` merge triggers that suite on ``main`` via the
  workflows' push paths, so the normal release flow has checks on the
  release SHA; for other SHAs the error message names the workflows to
  dispatch.
* The previous-installer fixture is the latest *stable* published release
  strictly below the current ``VERSION`` (pre-releases and drafts are
  skipped), with the asset name and SHA-256 digest taken from that release.
"""
import argparse
import base64
import json
import re
import subprocess
import sys
import urllib.parse

VERSION_RE = re.compile(r"^(\d+)\.(\d+)\.(\d+)(?:-pre-release-(\d+))?$")
STABLE_VERSION_RE = re.compile(r"^\d+\.\d+\.\d+$")
TAG_VERSION_RE = re.compile(r"^v?(\d+\.\d+\.\d+(?:-pre-release-\d+)?)$")
SHA_RE = re.compile(r"^[0-9a-fA-F]{40}$")
DIGEST_RE = re.compile(r"^[0-9a-f]{64}$")
DEFAULT_REPO = "Savage1001/refract"
# The direct-workflow suite a release SHA must have run on ``main``:
# native-linux-packages (account/build/verify), native-macos-package,
# native-windows-package (package) and native-windows (windows/native).
# Reusable-workflow runs from a release dispatch use prefixed names
# (``linux / build``) and deliberately do not match these exact names.
REQUIRED_RELEASE_CHECKS = (
    "account",
    "build",
    "install, use, and remove (Arch Linux)",
    "install, use, and remove (Debian 12)",
    "install, use, and remove (Ubuntu 24.04)",
    "Native macOS package (arm64)",
    "package",
    "windows",
    "native (macos-15)",
    "native (ubuntu-latest)",
)
REQUIRED_CI_WORKFLOWS = (
    "Native desktop",
    "Native Linux packages",
    "Native macOS package",
    "Native Windows package",
)
# Each required job must come from this exact workflow file (the Actions
# API ``path`` of its run), so a same-named check from another app or an
# unrelated workflow can never stand in for a required job.
REQUIRED_JOB_WORKFLOWS = {
    "account": ".github/workflows/native-linux-packages.yml",
    "build": ".github/workflows/native-linux-packages.yml",
    "install, use, and remove (Arch Linux)": ".github/workflows/native-linux-packages.yml",
    "install, use, and remove (Debian 12)": ".github/workflows/native-linux-packages.yml",
    "install, use, and remove (Ubuntu 24.04)": ".github/workflows/native-linux-packages.yml",
    "Native macOS package (arm64)": ".github/workflows/native-macos-package.yml",
    "package": ".github/workflows/native-windows-package.yml",
    "windows": ".github/workflows/native-windows.yml",
    "native (macos-15)": ".github/workflows/native-windows.yml",
    "native (ubuntu-latest)": ".github/workflows/native-windows.yml",
}
# The Linux ``account`` job runs only on pull requests, so on main it is
# legitimately skipped; every other required job must succeed outright.
SKIPPABLE_REQUIRED_CHECKS = frozenset({"account"})


class ReleaseGateError(Exception):
    """A fail-closed release-gate refusal with a user-readable reason."""


def parse_version(value):
    """Return a comparable tuple for ``X.Y.Z[-pre-release-N]``.

    A pre-release sorts before the stable release of the same base version,
    so ``0.3.5-pre-release-26 < 0.3.5 < 0.4.0``.
    """
    match = VERSION_RE.match(value.strip())
    if not match:
        raise ReleaseGateError(
            f"Invalid version {value!r}: expected X.Y.Z or X.Y.Z-pre-release-N."
        )
    major, minor, patch, pre_release = match.groups()
    if pre_release is not None and int(pre_release) < 1:
        raise ReleaseGateError(
            f"Invalid version {value!r}: pre-release number must be at least 1."
        )
    return (
        int(major),
        int(minor),
        int(patch),
        1 if pre_release is None else 0,
        int(pre_release or 0),
    )


def version_from_tag(tag):
    """Return the version named by a tag (``v1.2.3`` -> ``1.2.3``), or None."""
    if not isinstance(tag, str):
        return None
    match = TAG_VERSION_RE.match(tag.strip())
    if not match:
        return None
    version = match.group(1)
    try:
        parse_version(version)
    except ReleaseGateError:
        return None
    return version


def verify_tag_matches_version(tag, version):
    """Require a tag's version to equal the ``VERSION`` content exactly."""
    tag_version = version_from_tag(tag)
    if tag_version is None:
        raise ReleaseGateError(
            f"Ref {tag!r} is not a release tag "
            "(expected vX.Y.Z or vX.Y.Z-pre-release-N)."
        )
    version = version.strip()
    parse_version(version)  # raises with a clear message if malformed
    if tag_version != version:
        raise ReleaseGateError(
            f"VERSION ({version}) does not match tag {tag} "
            f"(version {tag_version}); refusing to release a mismatched tag."
        )
    return tag_version


def _release_fields(release):
    tag = release.get("tag_name") or release.get("tagName") or release.get("tag")
    draft = release.get("isDraft", release.get("draft", False))
    prerelease = release.get("isPrerelease", release.get("prerelease", False))
    has_assets = "assets" in release and release.get("assets") is not None
    assets = {}
    for asset in release.get("assets") or []:
        if not isinstance(asset, dict) or not asset.get("name"):
            continue
        digest = asset.get("digest")
        if isinstance(digest, str) and digest.startswith("sha256:"):
            digest = digest.split(":", 1)[1].lower()
        assets[asset["name"]] = digest
    return tag, bool(draft), bool(prerelease), has_assets, assets


def select_previous_release(releases, current_version, required_asset_templates=()):
    """Select the latest stable published release below ``current_version``.

    ``required_asset_templates`` are names containing ``{version}``, e.g.
    ``"Refract-Setup-{version}.exe"``.  The selected release must contain
    each asset with a SHA-256 digest from the release metadata; otherwise
    this fails loudly instead of silently substituting an older release.
    Accepts both REST release objects (``tag_name``/``prerelease``) and
    ``gh release list/view --json`` objects (``tagName``/``isPrerelease``).
    """
    current = parse_version(current_version)
    candidates = []
    for release in releases or []:
        if not isinstance(release, dict):
            continue
        tag, draft, prerelease, has_assets, assets = _release_fields(release)
        if draft or prerelease:
            continue
        version = version_from_tag(tag)
        if version is None or not STABLE_VERSION_RE.match(version):
            continue
        parsed = parse_version(version)
        if parsed < current:
            candidates.append((parsed, version, tag, has_assets, assets))
    if not candidates:
        raise ReleaseGateError(
            f"No published stable release below {current_version} exists; "
            "cannot derive the previous-installer fixture."
        )
    _, version, tag, has_assets, assets = max(candidates)
    digests = {}
    for template in required_asset_templates:
        try:
            name = template.format(version=version)
        except (KeyError, IndexError, ValueError) as error:
            raise ReleaseGateError(f"Invalid asset template {template!r}: {error}")
        if not has_assets:
            raise ReleaseGateError(
                f"Release {tag} was selected below {current_version} but its "
                "asset metadata was not fetched; fetch the release assets "
                "(gh release view) before deriving fixtures."
            )
        if name not in assets:
            raise ReleaseGateError(
                f"Latest stable release {tag} below {current_version} does "
                f"not contain required asset {name}; refusing to substitute "
                "an older release."
            )
        digest = assets[name]
        if not isinstance(digest, str) or not DIGEST_RE.match(digest):
            raise ReleaseGateError(
                f"Asset {name} in release {tag} has no usable SHA-256 digest "
                "in the release metadata; refusing an unverified fixture."
            )
        digests[name] = digest
    return {"version": version, "tag": tag, "assets": digests}


def _flatten_check_runs(payload):
    if isinstance(payload, dict):
        if isinstance(payload.get("check_runs"), list):
            return list(payload["check_runs"])
        return []
    if isinstance(payload, list):
        runs = []
        for item in payload:
            runs.extend(_flatten_check_runs(item))
        return runs
    return []


MAIN_RUN_EVENTS = frozenset({"push", "workflow_dispatch"})


def _run_attempt(run):
    value = run.get("_run_attempt", run.get("run_attempt"))
    try:
        return int(value or 1)
    except (TypeError, ValueError):
        return 1


def _check_id(run):
    value = str(run.get("id") or "")
    return int(value) if value.isdigit() else 0


def _run_recency(run):
    # Newest workflow run first (attempt numbers are scoped to one run and
    # must never outrank a newer run), then the attempt within that run
    # (a queued re-run has started_at null but a higher attempt), then id.
    created = (
        run.get("_run_created_at") or run.get("created_at")
        or run.get("started_at") or run.get("startedAt") or ""
    )
    try:
        workflow_run_id = int(run.get("_workflow_run_id") or 0)
    except (TypeError, ValueError):
        workflow_run_id = 0
    return (created, workflow_run_id, _run_attempt(run), _check_id(run))


def evaluate_check_runs(
    payload, exclude_run_id=None, required=REQUIRED_RELEASE_CHECKS, expected_sha=None
):
    """Fail closed unless the required CI suite succeeded on this SHA.

    Only check runs from the GitHub Actions app, belonging to the exact
    workflow file expected for that job (annotated as ``_workflow_path``
    by the fetch path) and — when ``expected_sha`` is given — to a run of
    that SHA count.  So runs from a previous (or the current) release
    dispatch, whose jobs carry prefixed names, and same-named checks from
    unrelated apps or workflows, can neither satisfy the gate nor mask a
    failed required job.  The newest attempt per job decides; a queued
    newer attempt therefore fails closed instead of falling back to an
    older success.  Every required job must conclude ``success``, except
    ``account`` which may be ``skipped`` on main.
    """
    required = tuple(required)
    latest = {}
    for run in _flatten_check_runs(payload):
        if not isinstance(run, dict):
            continue
        details_url = run.get("details_url") or run.get("html_url") or ""
        if exclude_run_id:
            match = re.search(r"/actions/runs/(\d+)/", details_url)
            if match and match.group(1) == str(exclude_run_id):
                continue
        name = run.get("name")
        if name not in required:
            continue
        app = run.get("app") if isinstance(run.get("app"), dict) else {}
        if app.get("slug") != "github-actions":
            continue
        workflow = run.get("_workflow_path") or run.get("workflow_path")
        if workflow != REQUIRED_JOB_WORKFLOWS.get(name):
            continue
        # Only direct runs on main count: pull_request runs check out the
        # synthetic merge commit, not the exact main SHA being released.
        if run.get("_workflow_event") not in MAIN_RUN_EVENTS:
            continue
        if run.get("_head_branch") != "main":
            continue
        if expected_sha and run.get("_head_sha") != expected_sha:
            continue
        recency = _run_recency(run)
        if name not in latest or recency > latest[name][0]:
            latest[name] = (recency, run)
    problems = []
    summaries = []
    for name in required:
        if name not in latest:
            continue
        run = latest[name][1]
        status = run.get("status") or "unknown"
        conclusion = run.get("conclusion")
        summaries.append(f"{name}: status={status} conclusion={conclusion or 'none'}")
        # The newest run's current attempt must itself report completed
        # and success, independently of the job rows and of any per-job
        # skipped allowance (e.g. account): missing/null/skipped run
        # verdicts fail closed instead of inheriting job rows.
        allowed = (
            frozenset({"success", "skipped"})
            if name in SKIPPABLE_REQUIRED_CHECKS
            else frozenset({"success"})
        )
        if run.get("_run_status") != "completed" or run.get("_run_conclusion") != "success":
            problems.append(
                f"Required check {name!r} belongs to a workflow run that did not "
                f"complete successfully (run status {run.get('_run_status')!r}, "
                f"conclusion {run.get('_run_conclusion')!r}); the release SHA must "
                "have the required CI suite completed successfully."
            )
        elif status != "completed":
            problems.append(
                f"Required check {name!r} is not completed (status {status!r}); "
                "the release SHA must have the required CI suite completed successfully."
            )
        elif conclusion not in allowed:
            problems.append(
                f"Required check {name!r} concluded {conclusion!r}; "
                "the release SHA must have the required CI suite completed successfully."
            )
    missing = [name for name in required if name not in latest]
    if missing:
        problems.append(
            "Required checks missing on the release SHA: "
            + ", ".join(repr(name) for name in missing)
            + ". Run the required CI workflows on main for this SHA first ("
            + ", ".join(REQUIRED_CI_WORKFLOWS)
            + "); a VERSION merge triggers them automatically."
        )
    return {
        "ok": not problems,
        "problems": problems,
        "checked": len(latest),
        "runs": summaries,
    }


def verify_commit_on_main(compare, sha, main_sha):
    """Require a tag's commit to be reachable from the main HEAD.

    ``compare`` is the GitHub compare object for ``<sha>...<main_sha>``:
    an ancestor (or equal) commit gives status ``ahead``/``identical``
    with ``behind_by`` 0; anything else means the tag was never merged.
    """
    status = compare.get("status") if isinstance(compare, dict) else None
    behind_by = compare.get("behind_by") if isinstance(compare, dict) else None
    if status not in ("ahead", "identical") or behind_by != 0:
        raise ReleaseGateError(
            f"Tag commit {sha} is not reachable from main HEAD {main_sha} "
            f"(compare status {status!r}, behind_by {behind_by!r}); "
            "refusing to release a commit that was never merged to main."
        )


def _run_gh(args):
    try:
        result = subprocess.run(
            ["gh", *args], capture_output=True, text=True, timeout=120, check=False
        )
    except FileNotFoundError:
        raise ReleaseGateError("gh CLI is required for release gating but was not found.")
    if result.returncode != 0:
        detail = (result.stderr or result.stdout or "").strip()
        raise ReleaseGateError(f"gh {' '.join(args)} failed: {detail}")
    if not result.stdout.strip():
        return None
    return json.loads(result.stdout)


def fetch_required_checks(repo, sha, exclude_run_id=None):
    """Fetch the required suite for a SHA from the four direct workflows.

    For each expected workflow, only runs on ``main`` (push or workflow
    dispatch) at this exact SHA are eligible; the newest such run wins
    and its *current attempt's* jobs are the effective results (queried
    per attempt, so a queued re-run cannot inherit older green rows).
    Any API failure propagates as a gate failure — never a silent
    fallback to older runs.  Returns a payload in check-run shape for
    :func:`evaluate_check_runs`.
    """
    workflows = []
    for path in REQUIRED_JOB_WORKFLOWS.values():
        if path not in workflows:
            workflows.append(path)
    synthesized = []
    for workflow_path in workflows:
        basename = workflow_path.rsplit("/", 1)[1]
        payload = _run_gh(
            [
                "api",
                f"repos/{repo}/actions/workflows/{basename}/runs"
                f"?head_sha={sha}&per_page=100",
            ]
        ) or {}
        runs = payload.get("workflow_runs") or []
        if (payload.get("total_count") or 0) > len(runs):
            raise ReleaseGateError(
                f"Too many runs of {workflow_path} for {sha} to verify in one page."
            )
        eligible = [
            item
            for item in runs
            if isinstance(item, dict)
            and item.get("path") == workflow_path
            and item.get("head_sha") == sha
            and item.get("head_branch") == "main"
            and item.get("event") in MAIN_RUN_EVENTS
            and str(item.get("id")) != str(exclude_run_id or "")
        ]
        if not eligible:
            continue
        newest = max(
            eligible, key=lambda item: (item.get("created_at") or "", int(item.get("id") or 0))
        )
        attempt = newest.get("run_attempt") or 1

        def attempt_jobs(number):
            jobs_payload = _run_gh(
                [
                    "api",
                    f"repos/{repo}/actions/runs/{newest.get('id')}/attempts/{number}/jobs?per_page=100",
                ]
            ) or {}
            jobs = jobs_payload.get("jobs") or []
            if (jobs_payload.get("total_count") or 0) > len(jobs):
                raise ReleaseGateError(
                    f"Too many jobs in run {newest.get('id')} attempt {number} to verify in one page."
                )
            return {
                job.get("name"): job
                for job in jobs
                if isinstance(job, dict) and job.get("name")
            }

        attempts_cache = {}

        def jobs_for_attempt(number):
            if number not in attempts_cache:
                attempts_cache[number] = attempt_jobs(number)
            return attempts_cache[number]

        by_name = jobs_for_attempt(attempt)
        annotations = {
            "_workflow_path": workflow_path,
            "_workflow_event": newest.get("event"),
            "_head_branch": newest.get("head_branch"),
            "_head_sha": newest.get("head_sha"),
            "_workflow_run_id": newest.get("id"),
            "_run_attempt": attempt,
            "_run_created_at": newest.get("created_at"),
            "_run_status": newest.get("status"),
            "_run_conclusion": newest.get("conclusion"),
            "app": {"slug": "github-actions"},
        }
        for job_name, expected_path in REQUIRED_JOB_WORKFLOWS.items():
            if expected_path != workflow_path:
                continue
            job = by_name.get(job_name)
            job_attempt = attempt
            if job is None:
                # Partial re-runs only re-report the re-run jobs in the
                # current attempt.  Reuse a job only when an earlier
                # attempt of this same run actually reported it; a job
                # reported by no attempt emits no row and fails the gate
                # as missing (never invent a result from the run verdict).
                for earlier in range(attempt - 1, 0, -1):
                    job = jobs_for_attempt(earlier).get(job_name)
                    if job is not None:
                        job_attempt = earlier
                        break
            if job is None:
                continue
            synthesized.append({
                "name": job_name,
                "status": job.get("status") or "unknown",
                "conclusion": job.get("conclusion"),
                "id": job.get("id"),
                "started_at": job.get("started_at"),
                **{**annotations, "_run_attempt": job_attempt},
            })
    return {"total_count": len(synthesized), "check_runs": synthesized}


def fetch_previous_release(repo, current_version, required_asset_templates=()):
    releases = _run_gh(
        [
            "release", "list", "--repo", repo, "--limit", "200",
            "--json", "tagName,isPrerelease,isDraft",
        ]
    )
    stub = select_previous_release(releases, current_version)
    view = _run_gh(
        [
            "release", "view", stub["tag"], "--repo", repo,
            "--json", "tagName,isPrerelease,isDraft,assets",
        ]
    )
    return select_previous_release([view], current_version, required_asset_templates)


def _gh_api(repo, path):
    return _run_gh(["api", f"repos/{repo}/{path}"])


def resolve_tag_to_sha(repo, tag):
    quoted = urllib.parse.quote(tag, safe="")
    ref = _gh_api(repo, f"git/ref/tags/{quoted}") or {}
    obj = ref.get("object") or {}
    if obj.get("type") == "tag":
        tagged = _gh_api(repo, f"git/tags/{obj.get('sha')}") or {}
        obj = tagged.get("object") or {}
    if obj.get("type") != "commit" or not SHA_RE.match(obj.get("sha") or ""):
        raise ReleaseGateError(f"Tag {tag} does not resolve to a commit SHA.")
    return obj["sha"]


def fetch_version_at_sha(repo, sha):
    payload = _gh_api(repo, f"contents/VERSION?ref={sha}") or {}
    content = payload.get("content")
    if payload.get("encoding") != "base64" or not content:
        raise ReleaseGateError(
            f"Could not read VERSION at {sha} from {repo} to verify the tag."
        )
    return base64.b64decode(content).decode("utf-8").strip()


def resolve_ref(requested, main_sha, main_version, repo):
    """Resolve a dispatch ref to (sha, version, mode), failing closed."""
    requested = requested.strip()
    if not SHA_RE.match(main_sha or ""):
        raise ReleaseGateError(f"Invalid main HEAD SHA {main_sha!r}.")
    if requested.lower() == main_sha.lower():
        parse_version(main_version)
        return requested.lower(), main_version.strip(), "main"
    if version_from_tag(requested) is not None:
        sha = resolve_tag_to_sha(repo, requested)
        version = fetch_version_at_sha(repo, sha)
        verify_tag_matches_version(requested, version)
        compare = _gh_api(repo, f"compare/{sha}...{main_sha}") or {}
        verify_commit_on_main(compare, sha, main_sha)
        return sha, version, "tag"
    raise ReleaseGateError(
        f"Ref {requested!r} is neither the current main HEAD SHA ({main_sha}) "
        "nor a release tag (v<version>); refusing to build an unvetted ref. "
        "Pass the latest main SHA, or the exact tag name whose VERSION matches."
    )


def _load_json_file(path):
    with open(path, encoding="utf-8") as stream:
        return json.load(stream)


def _parse_asset_args(items):
    parsed = []
    for item in items or []:
        key, separator, template = item.partition("=")
        if not separator or not re.fullmatch(r"[a-z][a-z0-9_]*", key) or not template:
            raise ReleaseGateError(
                f"Invalid --asset {item!r}: expected KEY=TEMPLATE with "
                "{version} in the template."
            )
        parsed.append((key, template))
    return parsed


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    subparsers = parser.add_subparsers(dest="command", required=True)

    check = subparsers.add_parser("check-runs", help="require green checks for a SHA")
    check.add_argument("--repo", default=DEFAULT_REPO)
    check.add_argument("--sha", help="commit SHA (fetched via gh api)")
    check.add_argument("--file", help="check-runs JSON payload file ('-' for stdin)")
    check.add_argument("--exclude-run-id", default=None)

    previous = subparsers.add_parser("previous", help="derive previous stable release")
    previous.add_argument("--repo", default=DEFAULT_REPO)
    previous.add_argument("--current-version", required=True)
    previous.add_argument(
        "--asset", action="append", default=[],
        help="KEY=TEMPLATE, repeatable; TEMPLATE contains {version}",
    )
    previous.add_argument("--releases-file", help="releases JSON payload file")

    resolve = subparsers.add_parser("resolve-ref", help="resolve a dispatch ref")
    resolve.add_argument("--requested", required=True)
    resolve.add_argument("--main-sha", required=True)
    resolve.add_argument("--main-version", required=True)
    resolve.add_argument("--repo", default=DEFAULT_REPO)

    args = parser.parse_args(argv)
    try:
        if args.command == "check-runs":
            if bool(args.sha) == bool(args.file):
                raise ReleaseGateError("check-runs needs exactly one of --sha or --file.")
            if args.file:
                payload = (
                    json.load(sys.stdin) if args.file == "-"
                    else _load_json_file(args.file)
                )
                subject = args.file
                expected_sha = None
            else:
                payload = fetch_required_checks(args.repo, args.sha, args.exclude_run_id)
                subject = args.sha
                expected_sha = args.sha
            result = evaluate_check_runs(
                payload, args.exclude_run_id, expected_sha=expected_sha
            )
            for summary in result["runs"]:
                print(summary)
            if not result["ok"]:
                for problem in result["problems"]:
                    print(f"Release gate failed: {problem}", file=sys.stderr)
                return 1
            print(
                f"Release gate: {result['checked']} latest check run(s) for "
                f"{subject} completed successfully."
            )
        elif args.command == "previous":
            assets = _parse_asset_args(args.asset)
            templates = [template for _key, template in assets]
            if args.releases_file:
                releases = _load_json_file(args.releases_file)
                if isinstance(releases, dict) and isinstance(releases.get("releases"), list):
                    releases = releases["releases"]
                selected = select_previous_release(
                    releases, args.current_version, templates
                )
            else:
                selected = fetch_previous_release(args.repo, args.current_version, templates)
            print(f"previous_version={selected['version']}")
            print(f"previous_tag={selected['tag']}")
            for key, template in assets:
                name = template.format(version=selected["version"])
                print(f"previous_asset_{key}={name}")
                print(f"previous_asset_{key}_sha256={selected['assets'][name]}")
        elif args.command == "resolve-ref":
            sha, version, mode = resolve_ref(
                args.requested, args.main_sha, args.main_version, args.repo
            )
            print(f"sha={sha}")
            print(f"version={version}")
            print(f"ref_mode={mode}")
    except ReleaseGateError as error:
        print(f"Release gate failed: {error}", file=sys.stderr)
        return 1
    except (OSError, json.JSONDecodeError) as error:
        print(f"Release gate failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
