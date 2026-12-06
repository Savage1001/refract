#!/usr/bin/env python3
"""Repo invariants that used to be prose in AGENTS.md/TODO.md (RF-047).

Stdlib-only, same pattern as scripts/release_gate.py. Each subcommand
exits nonzero and names the problem; AGENTS.md keeps only the judgment
calls automated checks cannot catch.

  todo-ids    RF- task ids: unique definitions, continuous 1..allocated,
              and Next task ID == allocated + 1 (no reuse, no drift).
  diff-scan   scan a unified diff's added lines for secrets / private data.
  tree        VERSION + release-notes naming, Rust only under native/,
              no `cargo +stable` in executable text, relative markdown
              links resolve, AGENTS.md stays within its byte budget,
              and no secret-shaped tracked filenames.
  all         todo-ids + tree.
"""
import argparse
import re
import subprocess
import sys
from pathlib import Path

# Root agent instructions must stay a stub for judgment calls; enforceable
# rules live here and in CI instead of growing AGENTS.md back.
AGENTS_MAX_BYTES = 800

RF_DEF_RE = re.compile(r"^- \[[ xX]\] \*\*RF-(\d+)\*\*", re.M)
RF_ALLOCATED_RE = re.compile(
    r"through \*\*RF-(\d+)\*\* have been allocated\.\s*Next task ID: \*\*RF-(\d+)\*\*"
)
VERSION_RE = re.compile(r"^(\d+)\.(\d+)\.(\d+)(?:-pre-release-(\d+))?$")
RELEASE_NOTES_RE = re.compile(
    r"^RELEASE-NOTES-(\d+\.\d+\.\d+(?:-pre-release-\d+)?)\.md$"
)
MD_LINK_RE = re.compile(r"\]\(\s*(<[^>]*>|[^\s)]+)")
MD_REF_DEF_RE = re.compile(r"^\s{0,3}\[[^\]]+\]:\s*(<[^>]+>|\S+)")
HUNK_RE = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")
RELEASE_VERSION_RE = re.compile(
    r"^(\d+)\.(\d+)\.(\d+)(?:-pre-release-(\d+))?$"
)

# (pattern name, regex). Findings report the pattern name only, never the
# matched text, so a real secret cannot leak into CI logs.
DIFF_PATTERNS = (
    ("private-key", re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----")),
    ("github-token", re.compile(r"(ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})")),
    ("aws-access-key", re.compile(r"AKIA[0-9A-Z]{16}")),
    (
        "personal-email",
        re.compile(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}"),
    ),
    (
        "user-profile-path",
        re.compile(r"[A-Za-z]:\\Users\\[^\\\s]+\\", re.IGNORECASE),
    ),
)
# Public by design: the owner's noreply author address shape and the
# security contact designated in SECURITY.md.
EMAIL_ALLOWLIST_RE = re.compile(
    r"^[^@\s]+@users\.noreply\.github\.com$|^nikhil\.somanchi@gmail\.com$"
)
# The one synthetic fixture path already used by the Rust tests
# (native/src/tex/build_cache.rs).
PATH_ALLOWLIST = ("C:\\Users\\paper\\",)

SECRET_FILENAME_RE = re.compile(
    r"(^|/)(\.env($|\.)|id_rsa|id_ed25519|.*\.pem$|.*\.key$)"
)


def check_todo_ids(text, min_allocated=None):
    """Return a list of problems with RF- allocation in TODO.md text.

    `min_allocated` (the allocated-through value at the base revision)
    rejects counter decreases, which would reopen retired ids for reuse.
    """
    match = RF_ALLOCATED_RE.search(text)
    if not match:
        return [
            "TODO.md header does not state allocated-through and "
            "next RF- ids in the expected form."
        ]
    allocated, next_id = int(match.group(1)), int(match.group(2))
    problems = []
    if min_allocated is not None and allocated < min_allocated:
        problems.append(
            f"TODO.md allocated-through fell from RF-{min_allocated:03d} "
            f"to RF-{allocated:03d}; ids are never reused."
        )
    if next_id != allocated + 1:
        problems.append(
            f"TODO.md Next task ID RF-{next_id:03d} != allocated-through "
            f"RF-{allocated:03d} + 1."
        )
    defined = [int(n) for n in RF_DEF_RE.findall(text)]
    seen, dupes = set(), set()
    for n in defined:
        if n in seen:
            dupes.add(n)
        seen.add(n)
    for n in sorted(dupes):
        problems.append(f"TODO.md defines RF-{n:03d} more than once.")
    beyond = sorted(n for n in seen if n > allocated)
    for n in beyond:
        problems.append(
            f"TODO.md defines RF-{n:03d} beyond allocated-through "
            f"RF-{allocated:03d} (advance the counter first, on main)."
        )
    missing = sorted(set(range(1, allocated + 1)) - seen)
    for n in missing:
        problems.append(
            f"TODO.md has no entry for allocated RF-{n:03d}; "
            "keep the entry or add a tombstone (ids are permanent)."
        )
    return problems


def scan_diff(text):
    """Return findings for secrets/private data on added diff lines.

    Each finding is (file, pattern name). Only added lines count; the
    allowlists above keep public-by-design values green.
    """
    findings = []

    def scan_added(added, current_file):
        for name, pattern in DIFF_PATTERNS:
            for hit in pattern.finditer(added):
                value = hit.group(0)
                if name == "personal-email" and EMAIL_ALLOWLIST_RE.match(value):
                    continue
                if name == "user-profile-path" and any(
                    value.lower() == allowed.lower() for allowed in PATH_ALLOWLIST
                ):
                    continue
                findings.append((current_file or "?", name))

    current_file = None
    # Lines remaining in the current hunk; while inside a hunk every "+"
    # line is an addition, even one whose content starts with "++".
    old_left = new_left = 0
    for line in text.splitlines():
        hunk = HUNK_RE.match(line)
        if hunk:
            old_left = int(hunk.group(2) or 1)
            new_left = int(hunk.group(4) or 1)
            continue
        if old_left or new_left:
            if line.startswith("+"):
                scan_added(line[1:], current_file)
                new_left -= 1
            elif line.startswith("-"):
                old_left -= 1
            elif line.startswith("\\"):
                pass
            else:
                old_left -= 1
                new_left -= 1
            continue
        if line.startswith("+++ "):
            current_file = line[4:].strip().lstrip("b/")
            continue
        if line.startswith("+"):
            scan_added(line[1:], current_file)
    return findings


def split_ls_files_z(raw):
    """Split `git ls-files -z` output (NUL-separated, never quoted)."""
    text = raw.decode("utf-8", errors="replace") if isinstance(raw, bytes) else raw
    return [name for name in text.split("\0") if name]


def uses_plus_stable(text):
    """True if a cargo command passes +stable as an early argument.

    Each shell segment is examined separately, and `cargo` only counts
    in command position (after an optional `run:` label or env
    assignments), so `cargo fmt && cargo +stable check` is caught while
    `echo cargo +stable` and comments are not.
    """
    for line in text.splitlines():
        if line.lstrip().startswith("#"):
            continue
        line = strip_shell_comment(line)
        for segment in split_shell_segments(line):
            tokens = [t.strip("\"'") for t in segment.split()]
            while tokens and tokens[0] in {"-", "run:"}:
                tokens = tokens[1:]
            while tokens and "=" in tokens[0] and not tokens[0].startswith("+"):
                tokens = tokens[1:]
            if tokens and tokens[0] == "cargo" and "+stable" in tokens[1:4]:
                return True
    return False


def strip_shell_comment(line):
    """Cut a `#` comment that starts outside any quoted string."""
    quote = None
    i = 0
    while i < len(line):
        ch = line[i]
        if quote == '"' and ch == "\\" and i + 1 < len(line):
            i += 2
            continue
        if quote:
            if ch == quote:
                quote = None
        elif ch in {"'", '"'}:
            quote = ch
        elif ch == "#" and (i == 0 or line[i - 1].isspace()):
            return line[:i]
        i += 1
    return line


def split_shell_segments(line):
    """Split on unquoted &&, ||, ;, |, and & (covers PowerShell's &)."""
    segments, current = [], []
    quote = None
    i = 0
    while i < len(line):
        ch = line[i]
        if quote:
            current.append(ch)
            if quote == '"' and ch == "\\" and i + 1 < len(line):
                current.append(line[i + 1])
                i += 2
                continue
            if ch == quote:
                quote = None
            i += 1
            continue
        if ch in {"'", '"'}:
            quote = ch
            current.append(ch)
            i += 1
            continue
        two = line[i : i + 2]
        if two in {"&&", "||"}:
            segments.append("".join(current))
            current = []
            i += 2
            continue
        if ch in {";", "|", "&"}:
            segments.append("".join(current))
            current = []
            i += 1
            continue
        current.append(ch)
        i += 1
    segments.append("".join(current))
    return segments


def tracked_files(root):
    """Tracked files via git, falling back to a working-tree walk."""
    try:
        out = subprocess.run(
            ["git", "ls-files", "-z"], cwd=root, capture_output=True,
            timeout=60, check=False,
        )
        if out.returncode == 0 and out.stdout.strip():
            return split_ls_files_z(out.stdout)
    except (OSError, subprocess.TimeoutExpired):
        pass
    skip = {".git", "dist", "target", "vendor", "__pycache__"}
    files = []
    for path in sorted(root.rglob("*")):
        if path.is_file() and not (set(path.relative_to(root).parts) & skip):
            files.append(str(path.relative_to(root)).replace("\\", "/"))
    return files


def check_tree(root):
    """Return problems with repo-wide invariants under `root`."""
    root = Path(root)
    problems = []

    agents = root / "AGENTS.md"
    if agents.is_file():
        size = agents.stat().st_size
        if size > AGENTS_MAX_BYTES:
            problems.append(
                f"AGENTS.md is {size} bytes (budget {AGENTS_MAX_BYTES}); "
                "move enforceable rules into scripts/repo_checks.py or CI."
            )
    else:
        problems.append("AGENTS.md is missing.")

    version_file = root / "VERSION"
    version = version_file.read_text(encoding="utf-8").strip() if version_file.is_file() else ""
    match = VERSION_RE.match(version)
    # Never echo VERSION's contents in diagnostics: a credential pasted
    # there by mistake must not land in CI logs.
    if not match or (match.group(4) is not None and int(match.group(4)) < 1):
        problems.append("VERSION is not X.Y.Z[-pre-release-N] with N >= 1.")
        match = None
    notes = {}
    for path in sorted(root.glob("RELEASE-NOTES-*.md")):
        name_match = RELEASE_NOTES_RE.match(path.name)
        version_match = (
            RELEASE_VERSION_RE.match(name_match.group(1)) if name_match else None
        )
        if (
            not version_match
            or (version_match.group(4) is not None and int(version_match.group(4)) < 1)
        ):
            problems.append(f"{path.name} does not name a valid version.")
        elif name_match.group(1) in notes:
            problems.append(f"duplicate release notes for {name_match.group(1)}.")
        else:
            notes[name_match.group(1)] = path.name

    files = tracked_files(root)
    for rel in files:
        if rel.endswith(".rs") and not rel.startswith("native/"):
            problems.append(f"Rust source outside native/: {rel}")
        if SECRET_FILENAME_RE.search(rel) and rel != ".env.example":
            problems.append(f"secret-shaped tracked filename: {rel}")

    self_rel = "scripts/repo_checks.py"
    for rel in files:
        if not (
            rel.startswith(".github/workflows/")
            or rel.startswith("scripts/")
        ) or rel == self_rel:
            continue
        path = root / rel
        if path.suffix not in {".yml", ".yaml", ".py", ".sh", ".ps1", ".nsi", ""}:
            continue
        try:
            text = path.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        if path.suffix == "" and not text.startswith("#!"):
            continue
        if uses_plus_stable(text):
            problems.append(
                f"{rel} passes +stable to cargo; "
                "rust-toolchain.toml pins the toolchain, plain cargo is correct."
            )

    md_files = [rel for rel in files if rel.endswith(".md")]
    for rel in md_files:
        path = root / rel
        try:
            text = path.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        # Fenced examples are not live links; reference definitions are.
        # Diagnostics name only file and line, never the raw target, so a
        # private address pasted into a link cannot reach CI logs.
        fence = None  # (char, opening run length); closer must match/exceed it
        pending_ref_lineno = None
        for lineno, line in enumerate(text.splitlines(), 1):
            stripped = line.lstrip()
            indent = len(line) - len(stripped)
            # Fences are indented by at most three spaces; a four-space
            # marker is ordinary block content, never a fence boundary.
            run_match = re.match(r"(`{3,}|~{3,})", stripped) if indent <= 3 else None
            if fence is None and run_match:
                fence = (run_match.group(1)[0], len(run_match.group(1)))
                pending_ref_lineno = None
                continue
            if fence is not None:
                # A closing fence is the marker alone (plus whitespace),
                # at least as long as the opening run.
                if (
                    run_match
                    and run_match.group(1)[0] == fence[0]
                    and len(run_match.group(1)) >= fence[1]
                    and stripped[len(run_match.group(1)) :].strip() == ""
                ):
                    fence = None
                continue
            targets = MD_LINK_RE.findall(line) + MD_REF_DEF_RE.findall(line)
            if pending_ref_lineno is not None:
                # The destination may begin on the immediately following
                # line (angle-bracket form included); a blank line
                # cancels the pending definition instead of consuming
                # later prose as its destination.
                dest = re.match(r"^\s*(<[^>]+>|\S+)", line)
                if dest:
                    targets.append(dest.group(1))
                pending_ref_lineno = None
            elif re.match(r"^\s{0,3}\[[^\]]+\]:\s*$", line):
                pending_ref_lineno = lineno
            for link in targets:
                if link.startswith("<") and link.endswith(">"):
                    link = link[1:-1]
                target = link.split("#", 1)[0]
                if not target or "://" in target or target.startswith("mailto:"):
                    continue
                try:
                    exists = (path.parent / target).exists()
                except OSError:
                    # e.g. overlong targets raise instead of returning
                    # False on newer Pythons; never let a traceback
                    # echo the raw target into CI logs.
                    exists = False
                if not exists:
                    problems.append(f"{rel}:{lineno} links to a missing target.")
    return problems


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)

    todo = sub.add_parser("todo-ids", help="check RF- allocation in TODO.md")
    todo.add_argument("--todo", help="TODO.md path (default: repo root TODO.md)")
    todo.add_argument(
        "--base-rev",
        help="git revision whose TODO.md counter this one must not decrease",
    )

    diff = sub.add_parser("diff-scan", help="scan a unified diff (stdin or --diff)")
    diff.add_argument("--diff", help="diff file path ('-' or omitted: stdin)")

    tree = sub.add_parser("tree", help="check repo-wide invariants")
    tree.add_argument("--root", help="repo root (default: parent of scripts/)")

    all_parser = sub.add_parser("all", help="todo-ids + tree")
    all_parser.add_argument(
        "--base-rev",
        help="git revision whose TODO.md counter this one must not decrease",
    )

    args = parser.parse_args(argv)
    root = Path(__file__).resolve().parent.parent
    problems = []

    if args.command in ("todo-ids", "all"):
        todo_path = Path(args.todo) if getattr(args, "todo", None) else root / "TODO.md"
        try:
            text = todo_path.read_text(encoding="utf-8")
        except OSError as error:
            print(f"repo_checks: cannot read {todo_path}: {error}", file=sys.stderr)
            return 1
        min_allocated = None
        base_rev = getattr(args, "base_rev", None)
        if base_rev:
            try:
                shown = subprocess.run(
                    ["git", "show", f"{base_rev}:TODO.md"],
                    cwd=root, capture_output=True, text=True,
                    encoding="utf-8", timeout=60, check=False,
                )
                base_match = RF_ALLOCATED_RE.search(shown.stdout or "")
                if shown.returncode != 0 or not base_match:
                    print(
                        f"repo_checks: cannot read TODO.md at {base_rev}.",
                        file=sys.stderr,
                    )
                    return 1
                min_allocated = int(base_match.group(1))
            except (OSError, subprocess.TimeoutExpired):
                print(
                    f"repo_checks: cannot read TODO.md at {base_rev}.",
                    file=sys.stderr,
                )
                return 1
        problems += check_todo_ids(text, min_allocated=min_allocated)

    if args.command == "diff-scan":
        if args.diff and args.diff != "-":
            try:
                text = Path(args.diff).read_text(encoding="utf-8", errors="replace")
            except OSError as error:
                print(f"repo_checks: cannot read {args.diff}: {error}", file=sys.stderr)
                return 1
        else:
            text = sys.stdin.read()
        findings = scan_diff(text)
        for file, pattern in findings:
            print(f"diff-scan: {file}: {pattern}", file=sys.stderr)
        if findings:
            print(
                f"repo_checks: {len(findings)} secret/private-data finding(s) "
                "on added lines; remove them before submitting.",
                file=sys.stderr,
            )
            return 1
        print("repo_checks: diff-scan clean.")
        return 0

    if args.command in ("tree", "all"):
        problems += check_tree(Path(args.root) if getattr(args, "root", None) else root)

    if problems:
        for problem in problems:
            print(f"repo_checks: {problem}", file=sys.stderr)
        return 1
    print(f"repo_checks: {args.command} ok.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
