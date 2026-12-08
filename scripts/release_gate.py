#!/usr/bin/env python3
"""Release trust-chain helpers (RF-037).

Stdlib-only so the same logic runs on a Linux release runner, is imported by
``scripts/native-windows/verify.py`` on Windows, and is unit-tested locally
with fake API payloads (``scripts/test_release_gate.py``).

Rules implemented here:

* A release may be built only from current main. A supplied release tag
  must point to that commit and match its VERSION, including any
  -pre-release-N suffix.
* The release workflow builds and verifies its artifacts within the same run.
* The previous-installer fixture is the latest *stable* published release
  strictly below the current ``VERSION`` (pre-releases and drafts are
  skipped), with the asset name and SHA-256 digest taken from that release.
"""
import argparse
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


def fetch_previous_release(repo, current_version, required_asset_templates=()):
    pages = _run_gh(
        ["api", "--paginate", "--slurp", f"repos/{repo}/releases?per_page=100"]
    )
    if not isinstance(pages, list) or any(not isinstance(page, list) for page in pages):
        raise ReleaseGateError("GitHub did not return a paginated release list.")
    releases = (release for page in pages for release in page)
    return select_previous_release(releases, current_version, required_asset_templates)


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


def resolve_ref(requested, main_sha, main_version, repo):
    """Resolve a dispatch ref to (sha, version, mode), failing closed."""
    requested = requested.strip()
    if not SHA_RE.match(main_sha or ""):
        raise ReleaseGateError(f"Invalid main HEAD SHA {main_sha!r}.")
    main_version = main_version.strip()
    parse_version(main_version)
    if requested.lower() == main_sha.lower():
        return main_sha.lower(), main_version, "main"
    if version_from_tag(requested) is not None:
        verify_tag_matches_version(requested, main_version)
        sha = resolve_tag_to_sha(repo, requested)
        if sha.lower() != main_sha.lower():
            raise ReleaseGateError(
                f"Tag {requested} points to {sha}; release installers must use "
                f"the current main HEAD ({main_sha})."
            )
        return main_sha.lower(), main_version, "tag"
    raise ReleaseGateError(
        f"Ref {requested!r} is neither the current main HEAD SHA ({main_sha}) "
        "nor its matching release tag. Pass the latest main SHA or its release tag."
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
        if args.command == "previous":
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
