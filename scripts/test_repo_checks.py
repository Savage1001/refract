#!/usr/bin/env python3
"""Offline harness for repo_checks.py (RF-047).

Run with: python3 scripts/test_repo_checks.py
"""
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import repo_checks  # noqa: E402
from repo_checks import check_todo_ids, scan_diff  # noqa: E402


def todo_text(allocated=2, next_id=3, defined=(1, 2)):
    lines = [
        f"Task IDs: **RF-001** through **RF-{allocated:03d}** have been "
        f"allocated. Next task ID: **RF-{next_id:03d}**.",
        "",
    ]
    for n in defined:
        lines.append(f"- [x] **RF-{n:03d}** Task {n} (see RF-001 for context).")
    return "\n".join(lines) + "\n"


class TodoIdTests(unittest.TestCase):
    def test_valid_passes(self):
        self.assertEqual(check_todo_ids(todo_text()), [])

    def test_duplicate_fails(self):
        problems = check_todo_ids(todo_text(defined=(1, 2, 2)))
        self.assertTrue(any("more than once" in p for p in problems), problems)

    def test_stale_counter_fails(self):
        problems = check_todo_ids(todo_text(next_id=9))
        self.assertTrue(any("Next task ID" in p for p in problems), problems)

    def test_beyond_allocated_fails(self):
        problems = check_todo_ids(todo_text(defined=(1, 2, 3)))
        self.assertTrue(any("beyond allocated" in p for p in problems), problems)

    def test_missing_entry_fails(self):
        problems = check_todo_ids(todo_text(allocated=3, next_id=4, defined=(1, 3)))
        self.assertTrue(any("no entry for allocated RF-002" in p for p in problems), problems)

    def test_prose_mentions_are_not_definitions(self):
        text = todo_text() + "\nFollow-up to RF-002, see also RF-999.\n"
        self.assertEqual(check_todo_ids(text), [])

    def test_missing_header_fails(self):
        self.assertTrue(check_todo_ids("- [x] **RF-001** Only.\n"))

    def test_counter_decrease_fails(self):
        problems = check_todo_ids(todo_text(), min_allocated=5)
        self.assertTrue(any("never reused" in p for p in problems), problems)


def diff(*lines):
    return "\n".join(lines) + "\n"


class DiffScanTests(unittest.TestCase):
    def test_added_secret_patterns_flagged(self):
        # Payloads are assembled from fragments so this file does not trip
        # the diff scan on the PR that adds it.
        cases = {
            "private-key": "-----BEGIN OPENSSH PRIVATE " + "KEY-----",
            "github-token": "ghp_" + "A" * 36,
            "aws-access-key": "AKIA" + "1234567890ABCDEF",
            "personal-email": "someone4821" + "@" + "example.org",
            "user-profile-path": "C:\\Users\\" + "someone4821\\secret.txt",
        }
        for pattern, payload in cases.items():
            with self.subTest(pattern=pattern):
                findings = scan_diff(diff("+++ b/file.txt", f"+{payload}"))
                self.assertEqual(findings, [("file.txt", pattern)])

    def test_removed_and_context_lines_pass(self):
        text = diff(
            "+++ b/file.txt",
            "-ghp_" + "A" * 36,
            " someone4821" + "@" + "example.org in context",
            "-C:\\Users\\" + "someone4821\\secret.txt",
        )
        self.assertEqual(scan_diff(text), [])

    def test_allowlists_pass(self):
        text = diff(
            "+++ b/file.txt",
            "+author = 105253079+Savage1001@users.noreply.github.com",
            "+contact nikhil.somanchi@gmail.com (see SECURITY.md)",
            r"+fixture C:\Users\paper\doc.tex",
        )
        self.assertEqual(scan_diff(text), [])

    def test_empty_diff_passes(self):
        self.assertEqual(scan_diff(""), [])

    def test_added_line_starting_with_pluses_inside_hunk_is_scanned(self):
        # A complete git diff whose added content itself starts with "++":
        # header-prefix heuristics would skip it, hunk tracking must not.
        text = diff(
            "diff --git a/f.txt b/f.txt",
            "--- a/f.txt",
            "+++ b/f.txt",
            "@@ -1,1 +1,2 @@",
            " context",
            "+++ghp_" + "A" * 36,
        )
        self.assertEqual(scan_diff(text), [("f.txt", "github-token")])

    def test_secret_value_never_reported(self):
        findings = scan_diff(diff("+++ b/f", "+ghp_" + "B" * 36))
        self.assertEqual(findings, [("f", "github-token")])


class PlusStableTests(unittest.TestCase):
    def test_cargo_plus_stable_flagged(self):
        # Assembled from fragments so this file does not trip the check.
        self.assertTrue(repo_checks.uses_plus_stable("cargo " + "+stable build\n"))
        self.assertTrue(repo_checks.uses_plus_stable("run: cargo " + "+stable test\n"))

    def test_unrelated_plus_stable_passes(self):
        self.assertFalse(
            repo_checks.uses_plus_stable("cargo fmt && echo " + "+stable\n")
        )
        self.assertFalse(
            repo_checks.uses_plus_stable("# never run cargo " + "+stable\n")
        )
        self.assertFalse(
            repo_checks.uses_plus_stable("cargo build # not " + "+stable here\n")
        )

    def test_each_segment_is_checked_in_command_position(self):
        self.assertTrue(
            repo_checks.uses_plus_stable("cargo fmt && cargo " + "+stable check\n")
        )
        self.assertFalse(
            repo_checks.uses_plus_stable("echo cargo " + "+stable check\n")
        )

    def test_quoted_forms_and_escapes(self):
        # A # inside quotes is not a comment, so the later segment counts.
        self.assertTrue(
            repo_checks.uses_plus_stable('echo "build #2" && cargo ' + "+stable check\n")
        )
        self.assertTrue(
            repo_checks.uses_plus_stable('cargo "' + '+stable" check\n')
        )
        self.assertTrue(
            repo_checks.uses_plus_stable('- run: "cargo ' + '+stable check"\n')
        )
        self.assertFalse(
            repo_checks.uses_plus_stable('echo "a \\" cargo ' + "+stable check\n")
        )

    def test_workflow_and_powershell_prefixes(self):
        self.assertTrue(
            repo_checks.uses_plus_stable("- run: cargo " + "+stable check\n")
        )
        self.assertTrue(
            repo_checks.uses_plus_stable("& cargo " + "+stable check\n")
        )
        self.assertFalse(
            repo_checks.uses_plus_stable(
                'echo "literal cargo fmt; cargo ' + '+stable check"\n'
            )
        )

    def test_ls_files_z_keeps_non_ascii_paths(self):
        raw = "café.rs\0native/main.rs\0".encode("utf-8")
        self.assertEqual(
            repo_checks.split_ls_files_z(raw), ["café.rs", "native/main.rs"]
        )


class TreeCheckTests(unittest.TestCase):
    def test_real_tree_passes(self):
        root = Path(__file__).resolve().parent.parent
        self.assertEqual(repo_checks.check_tree(root), [])

    def test_broken_link_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "AGENTS.md").write_text("# x\n[missing](nope.md)\n", encoding="utf-8")
            (root / "VERSION").write_text("0.4.1-pre-release-1\n", encoding="utf-8")
            (root / "TODO.md").write_text(todo_text(), encoding="utf-8")
            problems = repo_checks.check_tree(root)
            self.assertTrue(any("AGENTS.md:2" in p for p in problems), problems)
            self.assertFalse(any("nope.md" in p for p in problems), problems)

    def test_reference_links_and_fenced_examples(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "target.md").write_text("# t\n", encoding="utf-8")
            (root / "AGENTS.md").write_text(
                "# x\n[ok][ref]\n\n```md\n[bad](missing.md)\n```\n\n[ref]: target.md\n",
                encoding="utf-8",
            )
            (root / "VERSION").write_text("0.4.1-pre-release-1\n", encoding="utf-8")
            (root / "TODO.md").write_text(todo_text(), encoding="utf-8")
            self.assertEqual(repo_checks.check_tree(root), [])
            (root / "AGENTS.md").write_text("# x\n[ref]: missing.md\n", encoding="utf-8")
            problems = repo_checks.check_tree(root)
            self.assertTrue(any("AGENTS.md:2" in p for p in problems), problems)

    def test_invalid_version_contents_are_not_echoed(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            secret = "ghp_" + "Z" * 36
            (root / "AGENTS.md").write_text("# x\n", encoding="utf-8")
            (root / "VERSION").write_text(secret + "\n", encoding="utf-8")
            problems = repo_checks.check_tree(root)
            self.assertTrue(any("VERSION is not" in p for p in problems), problems)
            self.assertFalse(any(secret in p for p in problems), problems)

    def test_link_forms_and_no_target_echo(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "my file.md").write_text("# t\n", encoding="utf-8")
            (root / "VERSION").write_text("0.4.1-pre-release-1\n", encoding="utf-8")
            (root / "TODO.md").write_text(todo_text(), encoding="utf-8")
            email = "someone4821" + "@" + "example.org"
            (root / "AGENTS.md").write_text(
                "# x\n"
                "[good](<my file.md>)\n"
                "[titled](missing.md \"A title\")\n"
                f"[mail]({email})\n"
                "~~~\n[bad](also-missing.md)\n~~~\n"
                "[ref]: <my file.md>\n",
                encoding="utf-8",
            )
            problems = repo_checks.check_tree(root)
            self.assertFalse(any("my file" in p for p in problems), problems)
            self.assertFalse(any("also-missing" in p for p in problems), problems)
            self.assertFalse(any(email in p for p in problems), problems)
            broken = [p for p in problems if "AGENTS.md:" in p]
            self.assertEqual(len(broken), 2, problems)

    def test_prerelease_zero_notes_name_invalid(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "AGENTS.md").write_text("# x\n", encoding="utf-8")
            (root / "VERSION").write_text("0.4.1-pre-release-1\n", encoding="utf-8")
            (root / "RELEASE-NOTES-1.2.3-pre-release-00.md").write_text(
                "# notes\n", encoding="utf-8"
            )
            problems = repo_checks.check_tree(root)
            self.assertTrue(
                any("does not name a valid version" in p for p in problems), problems
            )

    def test_four_backtick_fence_and_next_line_reference(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "target.md").write_text("# t\n", encoding="utf-8")
            (root / "VERSION").write_text("0.4.1-pre-release-1\n", encoding="utf-8")
            (root / "TODO.md").write_text(todo_text(), encoding="utf-8")
            fence = "`" * 4
            (root / "AGENTS.md").write_text(
                "# x\n"
                f"{fence}md\n"
                "```\n[bad](missing.md)\n```\n"
                f"{fence}\n"
                "[ref]:\n"
                "target.md\n"
                "[broken](missing2.md)\n",
                encoding="utf-8",
            )
            problems = repo_checks.check_tree(root)
            self.assertEqual(problems, ["AGENTS.md:9 links to a missing target."], problems)
            (root / "AGENTS.md").write_text("# x\n[ref]:\nmissing3.md\n", encoding="utf-8")
            problems = repo_checks.check_tree(root)
            self.assertEqual(problems, ["AGENTS.md:3 links to a missing target."], problems)

    def test_link_lookup_oserror_is_reported_without_target(self):
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            secret = "someone4821" + "@" + "example.org"
            (root / "AGENTS.md").write_text(f"# x\n[mail]({secret})\n", encoding="utf-8")
            (root / "VERSION").write_text("0.4.1-pre-release-1\n", encoding="utf-8")
            (root / "TODO.md").write_text(todo_text(), encoding="utf-8")
            with mock.patch.object(
                Path, "exists", side_effect=OSError("boom")
            ):
                problems = repo_checks.check_tree(root)
            self.assertTrue(any("AGENTS.md:2" in p for p in problems), problems)
            self.assertFalse(any(secret in p for p in problems), problems)

    def test_next_line_angle_destination_and_fence_closer_text(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "my file.md").write_text("# t\n", encoding="utf-8")
            (root / "VERSION").write_text("0.4.1-pre-release-1\n", encoding="utf-8")
            (root / "TODO.md").write_text(todo_text(), encoding="utf-8")
            fence = "`" * 3
            (root / "AGENTS.md").write_text(
                "# x\n"
                "[ref]:\n"
                "<my file.md>\n"
                "[ref2]:\n"
                "\n"
                "Ordinary prose naming a missing word.\n"
                f"{fence}\n"
                "[bad](missing.md)\n"
                f"{fence} not a closer\n"
                "[bad2](missing2.md)\n"
                f"{fence}\n",
                encoding="utf-8",
            )
            # The angle destination resolves, the blank line cancels the
            # second pending definition (prose is not consumed), and the
            # text-suffixed fence line does not close the block, so both
            # example links stay unchecked.
            self.assertEqual(repo_checks.check_tree(root), [])

    def test_indented_fence_marker_and_pending_surviving_fence(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "VERSION").write_text("0.4.1-pre-release-1\n", encoding="utf-8")
            (root / "TODO.md").write_text(todo_text(), encoding="utf-8")
            fence = "`" * 3
            (root / "AGENTS.md").write_text(
                "# x\n"
                f"{fence}\n"
                "    ```\n"
                "[bad](missing.md)\n"
                f"{fence}\n"
                "[ref]:\n"
                f"{fence}\n"
                "code\n"
                f"{fence}\n"
                "proseword here\n",
                encoding="utf-8",
            )
            # The four-space marker does not close the fence (example link
            # stays unchecked), and entering the second fence clears the
            # pending reference so "proseword" is not treated as a target.
            self.assertEqual(repo_checks.check_tree(root), [])

    def test_agents_budget_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "AGENTS.md").write_bytes(b"x" * (repo_checks.AGENTS_MAX_BYTES + 1))
            (root / "VERSION").write_text("0.4.1-pre-release-1\n", encoding="utf-8")
            problems = repo_checks.check_tree(root)
            self.assertTrue(any("budget" in p for p in problems), problems)


if __name__ == "__main__":
    unittest.main(verbosity=2)
