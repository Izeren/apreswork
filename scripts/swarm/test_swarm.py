#!/usr/bin/env python3
# Copyright 2026 Aleksandr Iushmanov (@izeren)
# SPDX-License-Identifier: Apache-2.0

import contextlib
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import ledger as L

ISO = "2026-07-24T12:00:00+00:00"
LATER = "2026-07-25T12:00:00+00:00"
# scripts/swarm/test_swarm.py -> repo root is two levels up.
REPO_ROOT = Path(__file__).resolve().parents[2]
FINDERS = {
    "test": {"match": ["**/*.test.ts", "src-tauri/**/tests/**/*.rs"],
             "agents": ["code-smell-nitpicker", "doc-slop-reviewer",
                        "test-param-enforcer"]},
    "production": {"match": ["src/**", "src-tauri/src/**"],
                   "agents": ["code-smell-nitpicker", "doc-slop-reviewer"]}}


def sited(finding: dict) -> dict:
    """The finding with a line range, for a test that is not about the range."""
    return {"lines": [[1, 1]], **finding}


def make_repo(tmp: Path, mode="warn") -> Path:
    subprocess.run(["git", "init", "-q"], cwd=tmp, check=True)
    subprocess.run(["git", "config", "user.email", "t@test"], cwd=tmp, check=True)
    subprocess.run(["git", "config", "user.name", "t"], cwd=tmp, check=True)
    (tmp / ".quality").mkdir()
    (tmp / ".quality" / "gate.json").write_text(json.dumps({
        "mode": mode,
        "scope": ["**/*.test.ts", "src-tauri/**/tests/**/*.rs"],
        "finders": FINDERS}), encoding="utf-8")
    return tmp


class RepoCase(unittest.TestCase):
    MODE = "warn"

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.root = make_repo(Path(self._tmp.name), self.MODE)

    def tearDown(self):
        self._tmp.cleanup()

    def add(self, rel="a.test.ts", body="x\n") -> str:
        (self.root / rel).parent.mkdir(parents=True, exist_ok=True)
        (self.root / rel).write_text(body, encoding="utf-8")
        subprocess.run(["git", "add", "--", rel], cwd=self.root, check=True)
        return rel

    def log(self, rel, agent, findings, now=ISO) -> Path:
        """The looks of one finder in one round: a look that logs `findings`, then a
        look that finds nothing, which closes the looks."""
        L.log(self.root, rel, agent, {"findings": [sited(f) for f in findings]}, now)
        if findings:
            L.log(self.root, rel, agent, {"findings": []}, now)
        state = "unverified" if findings else "verified"
        return L.payload_path(self.root, agent, rel, state)

    def write_ledger(self, data: dict) -> None:
        (self.root / ".quality" / "ledger.json").write_text(
            json.dumps(data, indent=2), encoding="utf-8")

    def stage_ledger(self, data: dict) -> None:
        self.write_ledger(data)
        subprocess.run(["git", "add", "--", ".quality/ledger.json"],
                       cwd=self.root, check=True)


class ScopeTests(unittest.TestCase):
    """The scope this repo actually ships, not a copy of it.

    A glob is the only thing standing between a source file and no review at all:
    the gate asks for a review of a file if and only if the scope matches it, so a
    tree missing from these patterns is a tree nothing ever reviews. That gap is
    invisible — the gate passes quietly on the files it does not know about — so the
    assertion reads `.quality/gate.json` itself rather than a fixture that can drift.
    """

    CONFIG = L.load_config(REPO_ROOT)

    def test_production_and_test_code_are_both_in_scope(self):
        cases = [
            ("ts_prod", "src/lib/api.ts", True),
            ("ts_test", "src/lib/api.test.ts", True),
            ("ts_entrypoint", "src/main.ts", True),
            ("svelte", "src/lib/components/tasks/TaskRow.svelte", True),
            ("rust_prod", "src-tauri/src/scheduler/engine.rs", True),
            ("rust_entrypoint", "src-tauri/src/main.rs", True),
            ("rust_tests_dir", "src-tauri/src/scheduler/engine/tests/place.rs", True),
            # Not source under review: build config, tooling, and prose.
            ("build_config", "vite.config.ts", False),
            ("tooling", "scripts/swarm/ledger.py", False),
            ("doc", "docs/quality/design.md", False),
        ]
        for name, path, expected in cases:
            with self.subTest(name):
                self.assertEqual(L.in_scope(path, self.CONFIG["scope"]), expected)

    def test_scope_covers_every_tracked_source_file(self):
        """No tracked file under `src/` or `src-tauri/src/` escapes the gate.

        The path cases above pin the shape of the globs; this pins their reach. A new
        source extension or a new tree arrives unreviewed and otherwise silent.
        """
        tracked = subprocess.run(
            ["git", "-C", str(REPO_ROOT), "ls-files", "src", "src-tauri/src"],
            capture_output=True, text=True, check=True).stdout.split()
        source = [f for f in tracked
                  if Path(f).suffix in (".ts", ".js", ".svelte", ".rs")]
        self.assertTrue(source, "expected tracked source files to measure")
        missed = [f for f in source if not L.in_scope(f, self.CONFIG["scope"])]
        self.assertEqual(missed, [])

    def test_every_in_scope_file_has_a_finder_set(self):
        """A scope glob with no matching finder class is a file the gate demands a
        review of and nothing can ever review."""
        for path in ("src/lib/api.ts", "src/lib/api.test.ts", "src/main.ts",
                     "src/lib/components/tasks/TaskRow.svelte",
                     "src-tauri/src/scheduler/engine.rs",
                     "src-tauri/src/scheduler/engine/tests/place.rs"):
            with self.subTest(path):
                self.assertTrue(L.finders_for(path, self.CONFIG))


class FinderSetTests(unittest.TestCase):
    CONFIG = {"finders": FINDERS}

    def test_test_files_get_three_finders(self):
        self.assertEqual(L.finders_for("src/lib/a.test.ts", self.CONFIG),
                         ["code-smell-nitpicker", "doc-slop-reviewer",
                          "test-param-enforcer"])

    def test_production_files_get_two(self):
        self.assertEqual(L.finders_for("src/lib/a.ts", self.CONFIG),
                         ["code-smell-nitpicker", "doc-slop-reviewer"])

    def test_first_matching_class_wins(self):
        # a.test.ts matches BOTH classes; declaration order decides, so a test file
        # never silently loses test-param-enforcer.
        self.assertIn("test-param-enforcer",
                      L.finders_for("src/a.test.ts", self.CONFIG))

    def test_unmatched_file_has_no_finders(self):
        self.assertEqual(L.finders_for("docs/readme.md", self.CONFIG), [])


class NamingTests(unittest.TestCase):
    def test_payload_path(self):
        self.assertEqual(
            str(L.payload_path(Path("/repo"), "doc-slop-reviewer",
                               "src/lib/utils.test.ts", "verified")),
            "/repo/.swarm/doc-slop-reviewer.src__lib__utils.test.ts.verified")


class GitHelperTests(RepoCase):
    def test_write_blob_tracks_content(self):
        target = self.root / "a.test.ts"
        target.write_text("\n".join(f"line {i}" for i in range(100)) + "\n")
        old = L.write_blob(self.root, "a.test.ts")
        self.assertEqual(L.write_blob(self.root, "a.test.ts"), old)
        lines = target.read_text().splitlines()
        lines[0] = "changed 0"
        target.write_text("\n".join(lines) + "\n")
        self.assertNotEqual(L.write_blob(self.root, "a.test.ts"), old)

    def test_owes_review_on_any_difference(self):
        """One changed line is as unreviewed as a hundred — no tolerance band."""
        cases = [("never_reviewed", None, "abc", True),
                 ("findings_but_no_blob", {"findings": {}}, "abc", True),
                 ("same_content", {"blob": "abc"}, "abc", False),
                 ("one_line_moved", {"blob": "abc"}, "def", True),
                 ("not_in_index", {"blob": "abc"}, None, False)]
        for name, entry, blob, expected in cases:
            with self.subTest(name):
                self.assertEqual(L.owes_review(entry, blob), expected)

    def test_indexed_blobs_reads_every_tracked_path_at_once(self):
        (self.root / "a.test.ts").write_text("x\n")
        self.assertEqual(L.indexed_blobs(self.root), {})
        self.add()
        self.assertEqual(L.indexed_blobs(self.root),
                         {"a.test.ts": L.write_blob(self.root, "a.test.ts")})

    def test_indexed_blobs_survives_a_path_needing_quotes(self):
        """`git ls-files` C-quotes odd paths unless asked for NUL separation.

        A quoted key matches nothing in the ledger, so the file would read as never
        reviewed and block every commit with no way to clear it.
        """
        self.add("a b\"c.test.ts")
        self.assertIn("a b\"c.test.ts", L.indexed_blobs(self.root))

    def test_worktree_blobs_reads_disk_not_the_index(self):
        self.add()
        staged = L.indexed_blobs(self.root)["a.test.ts"]
        (self.root / "a.test.ts").write_text("y\n")
        self.assertNotEqual(L.worktree_blobs(self.root, ["a.test.ts"])["a.test.ts"],
                            staged)

    def test_relative_refuses_a_path_outside_the_root(self):
        """Failing open is worse here than failing loudly.

        An absolute path that survives into `payload_path` becomes a filename the repo
        has no file for, so `record` counts one finder fewer than reported and the file
        can never clear its set.
        """
        root = self.root.resolve()
        self.assertEqual(L.relative(root, str(root / "a.test.ts")), "a.test.ts")
        with self.assertRaises(ValueError):
            L.relative(root, str(root.parent / "outside.test.ts"))

    def test_update_ledger_reads_what_the_previous_write_left(self):
        L.update_ledger(self.root, lambda led: led.setdefault("a", {}).update(x=1))
        L.update_ledger(self.root, lambda led: led.setdefault("b", {}).update(y=2))
        self.assertEqual(L.load_ledger(self.root), {"a": {"x": 1}, "b": {"y": 2}})


class LogTests(RepoCase):
    def setUp(self):
        super().setUp()
        self.add()

    def test_minor_only_still_routes_to_verification(self):
        """An unjudged MINOR is indistinguishable from a false positive."""
        path = self.log("a.test.ts", "doc-slop-reviewer",
                        [{"severity": "MINOR", "summary": "NO RULE: vague comment"}])
        self.assertTrue(path.name.endswith(".unverified"))

    def test_a_clean_run_removes_a_stale_unverified_payload(self):
        stale = self.log("a.test.ts", "doc-slop-reviewer", [{"summary": "NO RULE: s"}])
        (self.root / "a.test.ts").write_text("fixed\n")
        clean = self.log("a.test.ts", "doc-slop-reviewer", [])
        self.assertFalse(stale.exists())
        self.assertTrue(clean.exists())

    def test_a_finding_removes_a_stale_verified_payload(self):
        clean = self.log("a.test.ts", "doc-slop-reviewer", [])
        dirty = self.log("a.test.ts", "doc-slop-reviewer", [{"summary": "NO RULE: s"}])
        self.assertFalse(clean.exists())
        self.assertTrue(dirty.exists())

    def test_normalize_defaults(self):
        item = L.normalize(sited({"summary": "dup body"}), "doc-slop-reviewer")
        self.assertEqual(item["symbol"], L.FILE_SCOPE)
        self.assertEqual(item["lines"], [[1, 1]])
        self.assertEqual(item["severity"], "MINOR")
        self.assertEqual(item["count"], 1)
        self.assertEqual(item["status"], "unverified")
        self.assertEqual(len(item["id"]), 36)

    def test_normalize_keeps_symbol_and_reads_a_count_out_of_text(self):
        item = L.normalize(sited({"summary": "s", "symbol": "renders()",
                                  "severity": "major", "count": "3 sites"}), "x")
        self.assertEqual((item["symbol"], item["severity"], item["count"]),
                         ("renders()", "MAJOR", 3))

    def test_ids_are_unique_per_finding(self):
        path = self.log("a.test.ts", "doc-slop-reviewer",
                        [{"summary": "NO RULE: one"}, {"summary": "NO RULE: two"}])
        payload = json.loads(path.read_text())
        self.assertEqual(len({f["id"] for f in payload["findings"]}), 2)

    def test_group_count_severity_rule(self):
        cases = [("tests [a, b, c]", "MAJOR"), ("tests [a, b]", "MINOR")]
        for summary, expected in cases:
            with self.subTest(summary):
                self.assertEqual(
                    L.normalize(sited({"summary": summary, "severity": "MINOR"}),
                                L.GROUP_RULE_AGENT)["severity"], expected)

    def test_basis_reads_the_citation_wherever_the_finder_put_it(self):
        cases = [("RULE(agent): \"A magic literal.\" 8 has no name", "rule"),
                 ("ORIGINAL: \"x\" RULE(doc-slop-reviewer): \"repeats\"", "rule"),
                 ("GROUP g: tests [a, b] — RULE(agent): \"Twin tests.\"", "rule"),
                 ("NO RULE: two names for one value", "none"),
                 ("NO RULE: unlike RULE(agent): \"x\", nothing covers this", "none"),
                 ("A number has no name. The literal 8", "uncited")]
        for summary, expected in cases:
            with self.subTest(summary):
                self.assertEqual(L.normalize(sited({"summary": summary}), "x")["basis"],
                                 expected)

    def test_the_payload_carries_its_round_and_the_count_of_its_looks(self):
        """The script counts the looks. A count that the finder writes is ignored."""
        first = self.log("a.test.ts", "doc-slop-reviewer", [])
        self.assertEqual(json.loads(first.read_text())["round"], 1)
        L.log(self.root, "a.test.ts", "doc-slop-reviewer",
              {"looks": 7, "findings": []}, ISO)
        again = json.loads(first.read_text())
        self.assertEqual((again["round"], again["looks"], again["open"]),
                         (2, 1, False))

    def test_a_run_past_the_round_limit_is_refused_and_writes_nothing(self):
        """The count is on disk: a compacted session does not remember its rounds."""
        for number in range(L.CONVERGENCE["max_rounds"]):
            (self.root / "a.test.ts").write_text(f"round {number}\n")
            path = self.log("a.test.ts", "doc-slop-reviewer", [{"summary": "NO RULE: s"}])
        before = path.read_text()
        (self.root / "a.test.ts").write_text("one more edit\n")
        with self.assertRaisesRegex(ValueError, "round limit 3 reached"):
            self.log("a.test.ts", "doc-slop-reviewer", [])
        self.assertEqual(path.read_text(), before)
        # Another finder on the same file has its own count.
        self.log("a.test.ts", "code-smell-nitpicker", [])

    def test_the_round_limit_comes_from_the_config(self):
        config = self.root / ".quality" / "gate.json"
        config.write_text(json.dumps({**json.loads(config.read_text()),
                                      "convergence": {"max_rounds": 1}}))
        self.log("a.test.ts", "doc-slop-reviewer", [])
        with self.assertRaisesRegex(ValueError, "round limit 1 reached"):
            self.log("a.test.ts", "doc-slop-reviewer", [])

    def test_bad_payloads_raise(self):
        with self.assertRaises(ValueError):
            L.normalize(sited({"summary": "  "}), "x")
        with self.assertRaises(ValueError):
            L.log(self.root, "a.test.ts", "x", {"findings": "nope"}, ISO)
        with self.assertRaisesRegex(ValueError, "finding 1"):
            L.log(self.root, "a.test.ts", "x",
                  {"findings": [sited({"summary": "NO RULE: ok"}), {"summary": ""}]},
                  ISO)

    def test_a_summary_that_does_not_start_with_a_citation_is_refused(self):
        """A citation after other text is easy to count wrong, so the finder gets an
        error that says how to correct the summary, and nothing is written."""
        cases = [("no_citation", "A number has no name. The literal 8"),
                 ("the_citation_after_original",
                  "ORIGINAL: \"x\" RULE(agent): \"A comment that repeats the code.\""),
                 ("the_citation_after_group",
                  "GROUP g: tests [a, b] — RULE(agent): \"Twin tests.\""),
                 ("rows_first", "ROWS g: t — domain 2, rows = 1, missing [false]"),
                 ("no_colon_after_the_citation", "RULE(agent) \"Twin tests.\" x")]
        for name, summary in cases:
            with self.subTest(name), self.assertRaisesRegex(
                    ValueError, r"finding 0: 'summary' must start with the rule"
                                r" citation.*RULE\(agent\): .*NO RULE: "):
                L.log(self.root, "a.test.ts", L.GROUP_RULE_AGENT,
                      {"findings": [sited({"summary": summary})]}, ISO)
        self.assertEqual(L.read_payloads(self.root), [])

    def test_a_summary_that_starts_with_a_citation_is_logged(self):
        """The `GROUP` text and the `ROWS` text of `test-param-enforcer` come after
        the citation, and the count of the merged tests is still read."""
        cases = [("RULE(agent): \"Twin tests.\" GROUP g: tests [a, b, c] — twins",
                  "rule", "MAJOR"),
                 ("RULE(agent): \"Missing rows over a finite domain.\" ROWS g: t —"
                  " domain 2, rows = 1, missing [false]", "rule", "MINOR"),
                 ("RULE(src/CLAUDE.md §Testing): \"Use it.each.\" GROUP g: tests"
                  " [a, b] — twins", "rule", "MINOR"),
                 ("NO RULE: GROUP g: tests [a, b] — the names differ", "none", "MINOR")]
        L.log(self.root, "a.test.ts", L.GROUP_RULE_AGENT,
              {"findings": [sited({"summary": summary}) for summary, _, _ in cases]},
              ISO)
        path = L.payload_path(self.root, L.GROUP_RULE_AGENT, "a.test.ts", "unverified")
        self.assertEqual([(f["summary"], f["basis"], f["severity"])
                          for f in json.loads(path.read_text())["findings"]], cases)


class LookTests(RepoCase):
    """A round gives a finder a maximum of five looks at a file, each by a new
    agent. The script merges the looks and decides who looks again."""
    AGENT = "doc-slop-reviewer"
    REPEATS_CODE = "RULE(agent): \"A comment that repeats the code.\" ORIGINAL: "
    MAGIC = "RULE(agent): \"A magic literal.\" "

    def setUp(self):
        super().setUp()
        self.rel = self.add(body="".join(f"line {n}\n" for n in range(1, 41)))
        self.path = L.payload_path(self.root, self.AGENT, self.rel, "unverified")

    def look(self, *findings, agent=AGENT) -> str:
        return L.log(self.root, self.rel, agent, {"findings": list(findings)}, ISO)

    def payload(self) -> dict:
        return json.loads(self.path.read_text())

    def finding(self, first, last) -> dict:
        return {"summary": f"{self.REPEATS_CODE}\"{first}\"", "lines": [[first, last]]}

    def new_content(self, text: str) -> None:
        """Other content and a new count of rounds, for one case of a table."""
        (self.root / self.rel).write_text(f"{text}\n" * 40)
        L.reset_rounds(self.root, [self.rel])

    def test_the_script_merges_the_looks_into_one_payload(self):
        self.assertIn("look 1 of 5, 2 new finding(s)",
                      self.look(self.finding(1, 2), self.finding(5, 6)))
        self.assertTrue(self.payload()["open"])
        self.assertIn("look 2 of 5, 1 new finding(s)", self.look(self.finding(9, 9)))
        merged = self.payload()
        self.assertEqual([(f["look"], f["lines"]) for f in merged["findings"]],
                         [(1, [[1, 2]]), (1, [[5, 6]]), (2, [[9, 9]])])
        self.assertEqual((merged["round"], merged["looks"], merged["open"]),
                         (1, 2, True))
        self.assertEqual(L.file_round(L.load_history(self.root), self.rel), 1,
                         "a look is not a round")

    def test_the_looks_stop_at_the_limit_or_at_a_look_with_nothing_new(self):
        cases = [("nothing_found", [[]], 2),
                 ("only_a_repeat", [[(1, 2)]], 2),
                 ("the_limit", [[(5, 6)], [(9, 9)], [(13, 13)], [(17, 17)]],
                  L.MAX_LOOKS)]
        for name, later_looks, looks in cases:
            with self.subTest(name):
                self.new_content(name)
                self.look(self.finding(1, 2))
                for sites in later_looks:
                    self.assertTrue(self.payload()["open"])
                    self.look(*(self.finding(*site) for site in sites))
                after = self.payload()
                self.assertEqual((after["looks"], after["open"]), (looks, False))
                with self.assertRaisesRegex(ValueError, "no look is owed"):
                    self.look(self.finding(20, 21))
                self.assertEqual(self.payload(), after)

    def test_a_first_look_with_no_finding_is_a_clean_review(self):
        self.look()
        clean = json.loads(L.payload_path(self.root, self.AGENT, self.rel,
                                          "verified").read_text())
        self.assertEqual((clean["looks"], clean["open"], clean["findings"]),
                         (1, False, []))

    def test_a_repeat_is_the_same_rule_on_lines_that_an_earlier_look_gave(self):
        """Only a finding that adds no site is dropped. A drop of a finding with a
        new site loses that site, and the fixer never sees it."""
        same_rule = self.finding(10, 20)["summary"]
        cases = [("inside_the_earlier_range", [[12, 14]], same_rule, True),
                 ("overlaps_the_earlier_range", [[18, 25]], same_rule, True),
                 ("the_rule_is_quoted_another_way", [[12, 14]],
                  "RULE(doc-slop-reviewer): \"a comment that repeats the code\" x", True),
                 ("one_site_is_new", [[12, 14], [30, 31]], same_rule, False),
                 ("other_lines", [[21, 25]], same_rule, False),
                 ("another_rule_on_the_same_lines", [[12, 14]], self.MAGIC + "8",
                  False),
                 ("no_rule_on_the_same_lines", [[12, 14]], "NO RULE: two names",
                  False)]
        for name, lines, summary, repeat in cases:
            with self.subTest(name):
                self.new_content(name)
                self.look(self.finding(10, 20))
                out = self.look({"summary": summary, "lines": lines})
                after = self.payload()
                self.assertEqual(len(after["findings"]), 1 if repeat else 2)
                self.assertEqual("1 repeat(s) of an earlier look dropped" in out,
                                 repeat)
                self.assertEqual([r["of"] for r in after.get("repeats", [])],
                                 [after["findings"][0]["id"]] if repeat else [])

    def test_two_findings_of_one_look_are_not_compared(self):
        self.look(self.finding(10, 20), self.finding(10, 20))
        self.assertEqual(len(self.payload()["findings"]), 2)

    def test_lines_are_read_in_each_form_that_a_finder_writes(self):
        cases = [([[12, 18], [40, 40]], [[12, 18], [40, 40]]),
                 ([12, 18], [[12, 18]]), (7, [[7, 7]]), ("12-18", [[12, 18]]),
                 (["30-31", 4, [9, 10]], [[4, 4], [9, 10], [30, 31]])]
        for value, expected in cases:
            with self.subTest(str(value)):
                self.assertEqual(L.parse_lines(value), expected)

    def test_a_finding_without_usable_lines_is_refused(self):
        cases = [("absent", None, "missing 'lines'"), ("empty", [], "missing 'lines'"),
                 ("zero", [[0, 3]], "bad 'lines'"), ("reversed", [[9, 3]], "bad 'lines'"),
                 ("text", "the whole file", "bad 'lines'"),
                 ("three_numbers", [[1, 2, 3]], "bad 'lines'"),
                 ("past_the_end", [[39, 41]], "the file has 40 line"),]
        for name, lines, message in cases:
            with self.subTest(name), self.assertRaisesRegex(ValueError, message):
                self.look({"summary": "NO RULE: s",
                           **({} if lines is None else {"lines": lines})})
        self.assertFalse(self.path.exists())

    def test_known_gives_a_look_the_findings_of_the_earlier_looks(self):
        self.assertNotIn("look", L.known(self.root, self.rel, self.AGENT))
        self.look(self.finding(3, 4))
        out = L.known(self.root, self.rel, self.AGENT)
        self.assertIn(f"this is look 2 on {self.rel}", out)
        self.assertIn("[look 1] <file> (MINOR) lines 3-4", out)
        self.assertIn(f"claim: {self.finding(3, 4)['summary']}", out)
        for other in ("code-smell-nitpicker", None):
            self.assertNotIn("[look 1]", L.known(self.root, self.rel, other),
                             "a finder reads only the looks of its own finder")

    def test_known_gives_no_finding_after_the_looks_of_the_round(self):
        """No memory of fixes: the next round starts with the upheld rejections
        only."""
        self.look(self.finding(3, 4))
        self.look()
        self.assertNotIn("[look 1]", L.known(self.root, self.rel, self.AGENT))
        payload = self.payload()
        L.resolve(self.root, self.path, payload,
                  {payload["findings"][0]["id"]}, {}, set(), {}, ISO)
        (self.root / self.rel).write_text("fixed\n")
        self.assertNotIn("[look 1]", L.known(self.root, self.rel, self.AGENT))

    def test_the_session_cannot_address_a_finding_while_a_look_is_owed(self):
        self.look(self.finding(3, 4))
        payload = self.payload()
        with self.assertRaisesRegex(ValueError, "a look is owed"):
            L.resolve(self.root, self.path, payload,
                      {payload["findings"][0]["id"]}, {}, set(), {}, ISO)
        self.assertIn(f"LOOK {self.rel}: (round 1 of 3) 3 finder(s) owe a look.",
                      L.status(self.root))

    def owed(self, **kwargs) -> list[str]:
        out = L.looks(self.root, kwargs.get("every", False), kwargs.get("limit", 30))
        return [line.replace(f"{self.root}/", "")
                for line in out.splitlines() if "\t" in line]

    def test_looks_lists_each_look_that_is_owed_and_no_other(self):
        every = [f"{self.rel}\t{agent}\tlook 1 of 5" for agent in FINDERS["test"]["agents"]]
        self.assertEqual(self.owed(), every)
        self.look(self.finding(3, 4))
        self.look(agent="code-smell-nitpicker")
        self.assertEqual(self.owed(), [f"{self.rel}\t{self.AGENT}\tlook 2 of 5",
                                       every[2]])
        self.look()
        self.look(agent="test-param-enforcer")
        self.assertEqual(L.looks(self.root, False, 30), "no look is owed\n")
        self.assertIn(f"FIX {self.rel}: (round 1 of 3, 1 finding(s))",
                      L.status(self.root))

    def test_looks_starts_the_next_round_after_the_fix_and_not_before(self):
        for agent in FINDERS["test"]["agents"]:
            self.look(self.finding(3, 4), agent=agent)
            self.look(agent=agent)
        (self.root / self.rel).write_text("fixed\n" * 40)
        self.assertEqual(self.owed(), [], "two payloads wait for the session")
        for path, payload in L.read_payloads(self.root):
            L.resolve(self.root, path, payload,
                      {f["id"] for f in payload["findings"]}, {}, set(), {}, ISO)
        self.assertEqual(len(self.owed()), 3)
        self.assertIn(f"RERUN {self.rel}: (round 1 of 3) Run the formatters.",
                      L.status(self.root))

    def test_looks_does_not_list_a_file_that_is_recorded_unless_all(self):
        for agent in FINDERS["test"]["agents"]:
            self.look(agent=agent)
        L.record(self.root)
        self.assertEqual(self.owed(), [])
        self.assertEqual(len(self.owed(every=True)), 3)

    def test_looks_prints_a_wave_and_says_how_many_wait(self):
        self.assertEqual(len(self.owed(limit=2)), 2)
        self.assertIn("2 of 3 owed look(s).", L.looks(self.root, False, 2))

    def test_a_look_that_no_agent_logs_goes_to_the_owner_after_three_tries(self):
        """An agent can answer and log nothing. The payload shows that, and the
        answer of the agent does not."""
        self.look(self.finding(3, 4))
        for agent in ("code-smell-nitpicker", "test-param-enforcer"):
            self.look(agent=agent)
        wanted = [f"{self.rel}\t{self.AGENT}\tlook 2 of 5"]
        for _ in range(L.LOOK_ATTEMPTS):
            self.assertNotIn("ESCALATE", L.status(self.root))
            self.assertEqual(self.owed(), wanted)
        self.assertEqual(self.owed(), [])
        out = L.status(self.root)
        self.assertTrue(out.startswith("VERDICT: ESCALATE\n"))
        self.assertIn(f"ESCALATE FILE {self.rel}: (round 1 of 3) no agent logged look"
                      f" 2 of {self.AGENT} after 3 tries.", out)
        L.reset_rounds(self.root, [self.rel])
        self.assertEqual(self.owed(), wanted)

    def test_a_logged_look_starts_the_count_of_tries_again(self):
        self.look(self.finding(3, 4))
        for _ in range(L.LOOK_ATTEMPTS - 1):
            self.owed()
        self.look(self.finding(9, 9))
        self.assertNotIn(self.AGENT,
                         L.load_history(self.root).get("asked", {}).get(self.rel, {}))
        self.assertIn(f"{self.rel}\t{self.AGENT}\tlook 3 of 5", self.owed())


class ResolveTests(RepoCase):
    def setUp(self):
        super().setUp()
        self.add()
        self.path = self.log("a.test.ts", "doc-slop-reviewer",
                             [{"summary": "NO RULE: one"}, {"summary": "NO RULE: two"}])
        self.payload = json.loads(self.path.read_text())
        self.ids = [f["id"] for f in self.payload["findings"]]

    def resolve(self, fixed=(), rejected=None, escalated=(), contradicts=None):
        return L.resolve(self.root, self.path, json.loads(self.path.read_text()),
                         set(fixed), dict(rejected or {}), set(escalated),
                         dict(contradicts or {}), ISO)

    def test_all_fixed_removes_the_payload(self):
        self.resolve(fixed=self.ids)
        self.assertFalse(self.path.exists())

    def test_a_rejection_keeps_the_payload_for_a_verifier(self):
        self.resolve(fixed=[self.ids[0]], rejected={self.ids[1]: "intentional"})
        after = json.loads(self.path.read_text())["findings"]
        self.assertEqual([f["status"] for f in after], ["fixed", "rejected"])
        self.assertEqual(after[1]["reason"], "intentional")

    def test_escalation_is_recorded_only_on_the_rejection(self):
        self.resolve(fixed=[self.ids[0]], rejected={self.ids[1]: "r"},
                     escalated=[self.ids[1]])
        after = json.loads(self.path.read_text())["findings"]
        self.assertNotIn("escalate", after[0])
        self.assertTrue(after[1]["escalate"])

    def test_every_finding_needs_a_mark(self):
        with self.assertRaisesRegex(ValueError, "every finding needs a mark"):
            self.resolve(fixed=[self.ids[0]])

    def test_contradictions_and_unknown_ids_are_refused(self):
        cases = [
            ("both", {"fixed": self.ids, "rejected": {self.ids[0]: "r"}},
             "both fixed and rejected"),
            ("escalate_without_rejection",
             {"fixed": self.ids, "escalated": [self.ids[0]]},
             "only applies to a rejection"),
            ("unknown", {"fixed": [*self.ids, "nope"]}, "no such finding"),
            ("contradicts_without_rejection",
             {"fixed": self.ids, "contradicts": {self.ids[0]: "earlier"}},
             "only applies to a rejection"),
            ("contradicts_an_id_the_history_does_not_have",
             {"fixed": [self.ids[0]], "rejected": {self.ids[1]: "r"},
              "contradicts": {self.ids[1]: "never-logged"}},
             "not a fixed finding in the history"),
        ]
        for name, kwargs, message in cases:
            with self.subTest(name), self.assertRaisesRegex(ValueError, message):
                self.resolve(**kwargs)

    def test_a_fixed_finding_outlives_its_payload_in_the_history(self):
        """The payload is deleted and the session is compacted; the text a later
        contradiction has to quote is in neither."""
        self.resolve(fixed=self.ids)
        self.assertFalse(self.path.exists())
        out = L.fixed_history(self.root, "a.test.ts")
        for fid in self.ids:
            self.assertIn(fid, out)
        self.assertIn("claim: NO RULE: one", out)
        self.assertIn("(round 1)", out)

    def test_a_rejected_finding_is_not_in_the_history(self):
        self.resolve(fixed=[self.ids[0]], rejected={self.ids[1]: "r"})
        self.assertNotIn(self.ids[1], L.fixed_history(self.root, "a.test.ts"))

    def second_round(self):
        """Round 1 fixed 'one' as its finder asked; round 2 objects to the result."""
        self.resolve(fixed=self.ids)
        self.path = self.log("a.test.ts", "code-smell-nitpicker",
                             [{"summary": "NO RULE: objects to the fix",
                               "fix": "undo it"}])
        return json.loads(self.path.read_text())["findings"][0]["id"]

    def test_a_contradiction_carries_the_earlier_finding_word_for_word(self):
        later = self.second_round()
        self.resolve(rejected={later: "the text is what the earlier fix asked for"},
                     contradicts={later: self.ids[0]})
        item = json.loads(self.path.read_text())["findings"][0]
        self.assertTrue(item["reason"].startswith(L.CONTRADICTION + ": "))
        self.assertEqual(item["contradicts"]["id"], self.ids[0])
        self.assertEqual(item["contradicts"]["summary"], "NO RULE: one")
        self.assertEqual(item["contradicts"]["agent"], "doc-slop-reviewer")

    def test_the_contradiction_prefix_is_not_written_twice(self):
        later = self.second_round()
        self.resolve(rejected={later: f"{L.CONTRADICTION}: same text"},
                     contradicts={later: self.ids[0]})
        reason = json.loads(self.path.read_text())["findings"][0]["reason"]
        self.assertEqual(reason.count(L.CONTRADICTION), 1)

    def test_an_upheld_contradiction_puts_both_findings_in_the_ledger(self):
        """The owner reads upheld rejections in the ledger diff; half a contradiction
        there says which rule fired and not which rule it fights."""
        later = self.second_round()
        self.resolve(rejected={later: "r"}, contradicts={later: self.ids[0]})
        L.rule(self.root, self.path, json.loads(self.path.read_text()),
               {later: "both rules fire on the same text"}, {}, {}, "v", LATER)
        record = L.load_ledger(self.root)["a.test.ts"]["findings"][later]
        self.assertEqual(record["contradicts"]["summary"], "NO RULE: one")
        self.assertNotIn(self.ids[0], L.known(self.root, "a.test.ts", None),
                         "a finder reads the ruling, never the earlier finding")

    def test_a_fixed_no_rule_finding_becomes_a_proposal(self):
        """A session that fixes a finding with no rule agreed that the defect is
        real: the strongest case for a rule, and the payload that held it is gone."""
        path = self.log("a.test.ts", "code-smell-nitpicker",
                        [{"summary": "NO RULE: two names for one value",
                          "symbol": "seed()", "fix": "drop the alias"},
                         {"summary": "RULE(agent): \"A magic literal.\" 8"}])
        ids = [f["id"] for f in json.loads(path.read_text())["findings"]]
        L.resolve(self.root, path, json.loads(path.read_text()), set(ids), {},
                  set(), {}, ISO)
        kept = L.load_ledger(self.root)["a.test.ts"]["proposals"]
        self.assertEqual(list(kept), [ids[0]])
        self.assertEqual(kept[ids[0]]["outcome"], "fixed")
        self.assertEqual(kept[ids[0]]["fix"], "drop the alias")
        self.assertNotIn("findings", L.load_ledger(self.root)["a.test.ts"],
                         "a session never writes an upheld rejection")


class RuleTests(RepoCase):
    def setUp(self):
        super().setUp()
        self.add()
        self.path = self.log("a.test.ts", "doc-slop-reviewer",
                             [{"summary": "NO RULE: one"}, {"summary": "NO RULE: two"}])
        self.ids = [f["id"] for f in json.loads(self.path.read_text())["findings"]]
        L.resolve(self.root, self.path, json.loads(self.path.read_text()),
                  {self.ids[0]}, {self.ids[1]: "intentional"}, set(), {}, ISO)

    def rule(self, upheld=None, denied=None, rules=None):
        return L.rule(self.root, self.path, json.loads(self.path.read_text()),
                      dict(upheld or {}), dict(denied or {}), dict(rules or {}),
                      "middle-swarm-verifier", LATER)

    def test_uphold_writes_the_finding_into_the_ledger_keyed_by_id(self):
        self.rule(upheld={self.ids[1]: "the fixture owns the clock"})
        entry = L.load_ledger(self.root)["a.test.ts"]
        self.assertEqual(list(entry["findings"]), [self.ids[1]])
        record = entry["findings"][self.ids[1]]
        self.assertEqual(record["session_reason"], "intentional")
        self.assertEqual(record["verifier_reason"], "the fixture owns the clock")
        self.assertEqual(record["verifier"], "middle-swarm-verifier")
        self.assertNotIn("id", record, "the id is the key; storing it twice is drift")

    def test_uphold_never_sets_the_blob(self):
        """A file with rulings and no blob still owes a review — that is `record`'s
        question, and it is not answered until the whole finder set is clean."""
        self.rule(upheld={self.ids[1]: "r"})
        self.assertNotIn("blob", L.load_ledger(self.root)["a.test.ts"])

    def test_uphold_removes_the_finding_and_the_last_fixed_one_ends_the_round(self):
        self.rule(upheld={self.ids[1]: "r"})
        self.assertFalse(self.path.exists())

    def test_deny_keeps_both_arguments_and_returns_it_to_the_session(self):
        self.rule(denied={self.ids[1]: "the clock is read at module scope"})
        item = [f for f in json.loads(self.path.read_text())["findings"]
                if f["id"] == self.ids[1]][0]
        self.assertEqual(item["status"], "unverified")
        self.assertNotIn("reason", item)
        self.assertEqual([p["status"] for p in item["prior"]],
                         ["rejected", "denied"])
        self.assertEqual(item["prior"][0]["reason"], "intentional")
        self.assertNotIn("findings", L.load_ledger(self.root)["a.test.ts"])

    def test_a_payload_of_upheld_rejections_only_is_a_clean_review(self):
        """The session changed nothing for it, so one more finder round reads the
        same content. In the last round there is no such round."""
        path = self.log("a.test.ts", "code-smell-nitpicker", [{"summary": "NO RULE: s"}])
        fid = json.loads(path.read_text())["findings"][0]["id"]
        L.resolve(self.root, path, json.loads(path.read_text()), set(), {fid: "r"},
                  set(), {}, ISO)
        out = L.rule(self.root, path, json.loads(path.read_text()), {fid: "agreed"},
                     {}, {}, "v", LATER)
        self.assertIn("the payload is clean", out)
        self.assertFalse(path.exists())
        clean = L.payload_path(self.root, "code-smell-nitpicker", "a.test.ts",
                               "verified")
        self.assertEqual(json.loads(clean.read_text())["findings"], [])

    def test_rejections_are_answered_in_full_and_fixed_ones_are_not_ruled_on(self):
        cases = [("partial", {}, "every rejection needs a ruling"),
                 ("fixed", {"upheld": {self.ids[0]: "r"}}, "not yours to rule on"),
                 ("both", {"upheld": {self.ids[1]: "r"},
                           "denied": {self.ids[1]: "r"}}, "both upheld and denied"),
                 ("unknown", {"upheld": {"nope": "r"}}, "no such finding")]
        for name, kwargs, message in cases:
            with self.subTest(name), self.assertRaisesRegex(ValueError, message):
                self.rule(**kwargs)

    def test_a_reason_is_required_on_both_sides(self):
        for flag in ("uphold", "deny"):
            with self.subTest(flag), self.assertRaises(ValueError):
                L.parse_pairs([f"{self.ids[1]}="], flag)

    def test_a_rule_proposal_rides_on_the_upheld_rejection(self):
        """No spool of its own: the proposal is only ever read next to the rejection
        that prompted it, and a separate file nothing reads back is a write-only sink."""
        self.rule(upheld={self.ids[1]: "r"},
                  rules={self.ids[1]: "fixtures own the clock"})
        record = L.load_ledger(self.root)["a.test.ts"]["findings"][self.ids[1]]
        self.assertEqual(record["rule"], "fixtures own the clock")
        self.assertIn("fixtures own the clock", L.known(self.root, "a.test.ts", None))

    def test_the_field_is_absent_when_no_rule_was_proposed(self):
        self.rule(upheld={self.ids[1]: "r"})
        self.assertNotIn(
            "rule", L.load_ledger(self.root)["a.test.ts"]["findings"][self.ids[1]])

    def test_a_rule_on_a_denial_is_kept_as_a_proposal(self):
        """A denied finding leaves no record in `findings`, and the verifier's result
        line does not survive a compacted session, so the rule goes to `proposals`."""
        out = self.rule(denied={self.ids[1]: "r"}, rules={self.ids[1]: "some rule"})
        self.assertIn("1 rule(s) proposed", out)
        entry = L.load_ledger(self.root)["a.test.ts"]
        self.assertNotIn("findings", entry)
        kept = entry["proposals"][self.ids[1]]
        self.assertEqual((kept["rule"], kept["outcome"], kept["summary"]),
                         ("some rule", "denied", "NO RULE: two"))
        self.assertIn("some rule", L.proposals(self.root))

    def test_a_rule_needs_a_ruling_in_the_same_call(self):
        with self.assertRaisesRegex(ValueError, "rides on a ruling"):
            self.rule(upheld={self.ids[1]: "r"}, rules={self.ids[0]: "some rule"})

    def test_fixing_a_denied_no_rule_finding_keeps_the_proposed_rule(self):
        path = self.log("a.test.ts", "code-smell-nitpicker",
                        [{"summary": "NO RULE: two names for one value"}])
        fid = json.loads(path.read_text())["findings"][0]["id"]
        L.resolve(self.root, path, json.loads(path.read_text()), set(), {fid: "r"},
                  set(), {}, ISO)
        L.rule(self.root, path, json.loads(path.read_text()), {}, {fid: "it is real"},
               {fid: "one value has one name"}, "v", LATER)
        L.resolve(self.root, path, json.loads(path.read_text()), {fid}, {}, set(), {},
                  LATER)
        kept = L.load_ledger(self.root)["a.test.ts"]["proposals"][fid]
        self.assertEqual((kept["rule"], kept["outcome"]),
                         ("one value has one name", "fixed"))
        self.assertEqual(kept["trail"], ["rejected", "denied", "fixed"])
        self.assertIn("addressed: rejected > denied > fixed", L.proposals(self.root))

    def test_each_outcome_of_a_no_rule_finding_is_in_the_ledger(self):
        """The owner reads each finding with no rule in the ledger diff, whatever the
        session and the verifier did with it. A finder never reads these records."""
        cases = [("fixed", "fixed", None, ["fixed"]),
                 ("upheld", "rejected", "upheld", ["rejected", "upheld"]),
                 ("denied", "rejected", "denied", ["rejected", "denied"]),
                 ("awaiting_a_verifier", "rejected", None, ["rejected"])]
        for name, mark, ruling, trail in cases:
            with self.subTest(name):
                rel = self.add(f"{name}.test.ts")
                summary = f"NO RULE: {name}"
                path = self.log(rel, "code-smell-nitpicker", [{"summary": summary}])
                fid = json.loads(path.read_text())["findings"][0]["id"]
                L.resolve(self.root, path, json.loads(path.read_text()),
                          {fid} if mark == "fixed" else set(),
                          {} if mark == "fixed" else {fid: "r"}, set(), {}, ISO)
                if ruling:
                    L.rule(self.root, path, json.loads(path.read_text()),
                           {fid: "v"} if ruling == "upheld" else {},
                           {fid: "v"} if ruling == "denied" else {}, {}, "v", LATER)
                kept = L.load_ledger(self.root)[rel]["proposals"][fid]
                self.assertEqual((kept["summary"], kept["trail"]), (summary, trail))
                # `known` reads `findings` only: the upheld rejection and nothing else.
                self.assertEqual(fid in L.known(self.root, rel, None),
                                 ruling == "upheld")

    def test_a_no_rule_finding_is_kept_and_a_cited_one_is_not(self):
        kept = L.load_ledger(self.root)["a.test.ts"]["proposals"]
        self.assertEqual({row["basis"] for row in kept.values()}, {"none"})
        path = self.log("a.test.ts", "code-smell-nitpicker",
                        [{"summary": "RULE(agent): \"A magic literal.\" 8"}])
        fid = json.loads(path.read_text())["findings"][0]["id"]
        L.resolve(self.root, path, json.loads(path.read_text()), {fid}, {}, set(), {},
                  ISO)
        entry = L.load_ledger(self.root)["a.test.ts"]
        self.assertNotIn(fid, entry["proposals"])
        self.assertEqual(entry["resolved"], 3)

    def test_a_denied_finding_is_counted_one_time(self):
        self.rule(denied={self.ids[1]: "it is real"})
        L.resolve(self.root, self.path, json.loads(self.path.read_text()),
                  set(self.ids), {}, set(), {}, LATER)
        self.assertEqual(L.load_ledger(self.root)["a.test.ts"]["resolved"], 2)

    def test_proposals_lists_every_source_and_close_removes_only_proposals(self):
        self.rule(upheld={self.ids[1]: "r"}, rules={self.ids[1]: "rule on an uphold"})
        self.write_ledger({**L.load_ledger(self.root), "b.test.ts": {
            "proposals": {"id-7": {"agent": "a", "summary": "NO RULE: x",
                                   "outcome": "fixed"}},
            "findings": {"id-8": {"agent": "a", "summary": "RULE(agent): \"r\" x",
                                  "rule": "an old ruling with a rule"}}}})
        out = L.proposals(self.root)
        self.assertIn("FINDINGS WITH NO RULE: 3.", out)
        self.assertIn("RULE CHANGES THAT A VERIFIER SUGGESTED: 1", out)
        self.assertIn("rule on an uphold", out)
        self.assertIn("[id-7] b.test.ts", out)
        self.assertIn("an old ruling with a rule", out)
        self.assertIn("closed 2 proposal(s)",
                      L.close_proposals(self.root, ["id-7", self.ids[1]], False))
        ledger = L.load_ledger(self.root)
        self.assertNotIn("proposals", ledger["b.test.ts"])
        self.assertIn(self.ids[1], ledger["a.test.ts"]["findings"])

    def test_close_all_starts_the_count_again(self):
        L.close_proposals(self.root, [], True)
        entry = L.load_ledger(self.root)["a.test.ts"]
        self.assertNotIn("proposals", entry)
        self.assertNotIn("resolved", entry)


class RecordTests(RepoCase):
    ALL = ("code-smell-nitpicker", "doc-slop-reviewer", "test-param-enforcer")

    def clean_run(self, rel="a.test.ts", agents=ALL):
        for agent in agents:
            self.log(rel, agent, [])

    def test_a_full_clean_set_records_the_blob_and_an_empty_findings_map(self):
        self.add()
        self.clean_run()
        L.record(self.root)
        self.assertEqual(L.load_ledger(self.root),
                         {"a.test.ts": {"blob": L.write_blob(self.root, "a.test.ts"),
                                        "findings": {}}})

    def test_recording_consumes_the_payloads(self):
        self.add()
        self.clean_run()
        L.record(self.root)
        self.assertEqual(L.read_payloads(self.root), [])
        self.assertIn("recorded 0 file(s)", L.record(self.root))

    def test_a_partial_finder_set_is_refused(self):
        """"No open payload" is a different question from "every finder ran"."""
        self.add()
        self.clean_run(agents=self.ALL[:2])
        self.assertIn("missing test-param-enforcer", L.record(self.root))
        self.assertEqual(L.load_ledger(self.root), {})

    def test_an_open_payload_on_the_file_is_refused(self):
        self.add()
        self.clean_run(agents=self.ALL[:2])
        self.log("a.test.ts", "test-param-enforcer", [{"summary": "NO RULE: s"}])
        self.assertIn("awaiting action", L.record(self.root))
        self.assertEqual(L.load_ledger(self.root), {})

    def test_finders_disagreeing_on_the_blob_are_refused(self):
        """Re-running one finder after a fix used to compile an entry claiming the
        new content while carrying findings that described the old."""
        self.add()
        self.clean_run(agents=self.ALL[:2])
        (self.root / "a.test.ts").write_text("changed\n")
        self.clean_run(agents=self.ALL[2:])
        self.assertIn("disagree on the blob", L.record(self.root))
        self.assertEqual(L.load_ledger(self.root), {})

    def test_a_file_that_left_the_tree_is_skipped(self):
        self.add()
        self.clean_run()
        (self.root / "a.test.ts").unlink()
        self.assertIn("no longer on disk", L.record(self.root))

    def test_recording_leaves_upheld_rejections_in_place(self):
        self.add()
        self.write_ledger({"a.test.ts": {"findings": {"id-1": {"summary": "s"}}}})
        self.clean_run()
        L.record(self.root)
        entry = L.load_ledger(self.root)["a.test.ts"]
        self.assertEqual(list(entry["findings"]), ["id-1"])
        self.assertIn("blob", entry)


class QueryTests(RepoCase):
    def test_known_renders_the_argument_and_flags_a_stale_ruling(self):
        self.add()
        blob = L.write_blob(self.root, "a.test.ts")
        self.write_ledger({"a.test.ts": {"blob": blob, "findings": {
            "id-1": {"agent": "doc-slop-reviewer", "symbol": "renders()",
                     "severity": "MINOR", "summary": "vague comment",
                     "session_reason": "it names the invariant",
                     "verifier_reason": "the invariant is not obvious", "blob": blob},
            "id-2": {"agent": "code-smell-nitpicker", "symbol": "<file>",
                     "severity": "MAJOR", "summary": "old claim",
                     "blob": "stale"}}}})
        out = L.known(self.root, "a.test.ts", None)
        self.assertIn("it names the invariant", out)
        self.assertIn("the invariant is not obvious", out)
        self.assertNotIn("STALE", out.split("[id-2]")[0])
        self.assertIn("STALE (the file changed after this ruling)", out.split("[id-2]")[1])
        self.assertIn("If the upheld reason is still true for the current code, do not"
                      " report the finding.", out)
        self.assertNotIn("judge", out)

    def test_known_filters_by_agent_and_says_so_when_there_is_nothing(self):
        self.add()
        self.write_ledger({"a.test.ts": {"findings": {
            "id-1": {"agent": "doc-slop-reviewer", "summary": "s"}}}})
        self.assertIn("[id-1]", L.known(self.root, "a.test.ts", "doc-slop-reviewer"))
        self.assertIn("no upheld rejections",
                      L.known(self.root, "a.test.ts", "code-smell-nitpicker"))

    def test_show_finds_an_open_finding_then_falls_back_to_the_ledger(self):
        self.add()
        path = self.log("a.test.ts", "doc-slop-reviewer", [{"summary": "NO RULE: open one"}])
        fid = json.loads(path.read_text())["findings"][0]["id"]
        self.write_ledger({"a.test.ts": {"findings": {"id-9": {"summary": "ruled"}}}})
        source, item = L.show(self.root, fid)
        self.assertIn("a.test.ts", source)
        self.assertEqual(item["summary"], "NO RULE: open one")
        source, item = L.show(self.root, "id-9")
        self.assertEqual(source, "ledger (a.test.ts)")
        self.assertEqual(item, {"id": "id-9", "summary": "ruled"})
        self.assertIsNone(L.show(self.root, "missing"))

    def test_plan_lists_what_owes_a_review_with_its_finder_set(self):
        self.add("a.test.ts")
        self.add("b.test.ts")
        self.write_ledger({"a.test.ts": {"blob": L.write_blob(self.root, "a.test.ts"),
                                         "findings": {}}})
        self.assertEqual(
            L.plan(self.root, False),
            "b.test.ts\tcode-smell-nitpicker,doc-slop-reviewer,test-param-enforcer\n")
        self.assertEqual(len(L.plan(self.root, True).splitlines()), 2)

    def test_plan_keeps_a_file_whose_round_is_still_open(self):
        """A reviewed-and-recorded blob does not mean the round is finished."""
        self.add()
        self.write_ledger({"a.test.ts": {"blob": L.write_blob(self.root, "a.test.ts"),
                                         "findings": {}}})
        self.assertEqual(L.plan(self.root, False), "")
        self.log("a.test.ts", "doc-slop-reviewer", [{"summary": "NO RULE: s"}])
        self.assertIn("a.test.ts", L.plan(self.root, False))

    def test_plan_drops_a_file_once_its_content_matches_again(self):
        self.add()
        self.write_ledger({"a.test.ts": {"blob": "stale", "findings": {}}})
        self.assertIn("a.test.ts", L.plan(self.root, False))


class ConvergenceTests(RepoCase):
    """`status` gives the verdict. The session does the action on each line and does
    not read the ledger, the rounds, or the limits."""
    CITED = {"summary": "RULE(agent): \"A magic literal.\" 8"}
    NO_RULE = {"summary": "NO RULE: two names for one value"}
    MAJOR = {**CITED, "severity": "MAJOR"}
    ALL = ("code-smell-nitpicker", "doc-slop-reviewer", "test-param-enforcer")

    def wave(self, findings, rel="a.test.ts"):
        """One round: the first finder of the set logs `findings`, the others none.
        Each round reads other content, as it does after a fix."""
        self.waves = getattr(self, "waves", 0) + 1
        (self.root / rel).write_text(f"content of wave {self.waves}\n")
        paths = [self.log(rel, agent, findings if agent == self.ALL[0] else [])
                 for agent in self.ALL]
        return paths[0]

    def resolve(self, path, fixed=False):
        payload = json.loads(path.read_text())
        ids = [f["id"] for f in payload["findings"]]
        L.resolve(self.root, path, payload, set(ids) if fixed else set(),
                  {} if fixed else {i: "r" for i in ids}, set(), {}, ISO)
        return ids

    def rule(self, path, upheld: bool):
        payload = json.loads(path.read_text())
        ids = {f["id"]: "v" for f in payload["findings"]}
        L.rule(self.root, path, payload, ids if upheld else {},
               {} if upheld else ids, {}, "v", LATER)

    def test_nothing_in_review_is_done(self):
        self.add()
        self.assertEqual(L.status(self.root),
                         "VERDICT: DONE\nNo file is in review and no stop rule"
                         " applies. Nothing to do.\n")

    def test_each_state_of_a_file_gives_one_action(self):
        self.add()
        path = self.wave([self.CITED])
        out = L.status(self.root)
        self.assertTrue(out.startswith("VERDICT: CONTINUE\n"))
        self.assertIn("FIX a.test.ts: (round 1 of 3, 1 finding(s))", out)

        self.resolve(path)
        self.assertIn("VERIFY a.test.ts: (round 1 of 3) 1 rejection(s)",
                      L.status(self.root))

        self.rule(path, upheld=True)
        out = L.status(self.root)
        self.assertIn("RECORD a.test.ts:", out)
        self.assertIn("recorded a.test.ts (3 finder(s), 1 of 3 round(s))",
                      L.record(self.root))
        self.assertTrue(L.status(self.root).startswith("VERDICT: DONE\n"))

    def test_a_fixed_file_needs_a_new_run(self):
        self.add()
        self.resolve(self.wave([self.CITED]), fixed=True)
        (self.root / "a.test.ts").write_text("fixed\n")
        out = L.status(self.root)
        self.assertTrue(out.startswith("VERDICT: CONTINUE\n"))
        self.assertIn("RERUN a.test.ts: (round 1 of 3)", out)

    def last_round(self, finding=None):
        self.add()
        for _ in range(3):
            path = self.wave([finding or self.CITED])
        return path

    def defer(self, path):
        payload = json.loads(path.read_text())
        ids = [f["id"] for f in payload["findings"]]
        L.resolve(self.root, path, payload, set(), {}, set(), {}, ISO, set(ids))
        return ids

    def deferred(self, rel="a.test.ts") -> dict:
        return L.load_ledger(self.root).get(rel, {}).get("deferred", {})

    def test_the_last_round_permits_no_edit(self):
        self.last_round()
        out = L.status(self.root)
        self.assertTrue(out.startswith("VERDICT: CONTINUE\n"))
        self.assertIn("LAST ROUND a.test.ts: (round 3 of 3, 1 finding(s)) Do not edit",
                      out)
        self.assertIn("`ledger.py escalate a.test.ts`", out)

    def test_upheld_rejections_in_the_last_round_record_with_no_new_round(self):
        path = self.last_round()
        self.resolve(path)
        self.rule(path, upheld=True)
        self.assertIn("RECORD a.test.ts:", L.status(self.root))
        self.assertIn("recorded 1 file(s)", L.record(self.root))

    def test_the_stop_conditions_of_the_last_round_escalate_the_file(self):
        def denied(path):
            self.resolve(path)
            self.rule(path, upheld=False)

        def agreed(path):
            L.escalate(self.root, "a.test.ts", ISO)

        def edited(path):
            (self.root / "a.test.ts").write_text("edited\n")

        def fixed(path):
            self.resolve(path, fixed=True)
            (self.root / "a.test.ts").write_text("edited\n")

        cases = [("a_verifier_denied", denied, "a verifier denied a rejection"),
                 ("the_session_agrees", agreed, "the session agrees with a finding"),
                 ("edited_with_open_findings", edited, "the file changed after"),
                 ("edited_and_resolved", fixed, "the file has no clean review")]
        for name, act, reason in cases:
            with self.subTest(name):
                act(self.last_round(self.MAJOR))
                out = L.status(self.root)
                self.assertTrue(out.startswith("VERDICT: ESCALATE\n"))
                self.assertIn(f"ESCALATE FILE a.test.ts: (round 3 of 3) {reason}", out)
                self.assertIn("Continue with the other files.", out)
                for path, _ in L.read_payloads(self.root):
                    path.unlink()
                L.reset_rounds(self.root, ["a.test.ts"])

    def test_defer_is_refused_for_a_major_finding_and_before_the_last_round(self):
        self.add()
        early = self.wave([self.CITED])
        with self.assertRaisesRegex(ValueError, "has a\n? ?round left"):
            self.defer(early)
        self.wave([self.CITED])
        major = self.wave([self.MAJOR])
        with self.assertRaisesRegex(ValueError, "a MAJOR finding cannot be deferred"):
            self.defer(major)
        self.assertEqual(self.deferred(), {})
        self.assertTrue(major.exists())

    def test_a_deferred_finding_is_open_again_when_the_file_changes(self):
        """The full cycle: defer, record, change the file, the finding is open again."""
        rel, finder = "a.test.ts", self.ALL[0]
        path = self.last_round()
        (fid,) = self.defer(path)
        row = self.deferred()[fid]
        self.assertEqual((row["agent"], row["symbol"], row["severity"], row["summary"]),
                         (finder, L.FILE_SCOPE, "MINOR", self.CITED["summary"]))
        for out in (L.status(self.root), L.proposals(self.root),
                    L.known(self.root, rel, finder), L.known(self.root, rel, None)):
            self.assertIn(f"[{fid}] {rel} — {finder}", out)
        self.assertNotIn(fid, L.known(self.root, rel, self.ALL[1]))
        self.assertEqual(L.show(self.root, fid)[0], f"ledger ({rel})")

        # The file is recorded, and the deferred finding blocks nothing.
        self.assertIn("RECORD a.test.ts:", L.status(self.root))
        self.assertIn("recorded 1 file(s)", L.record(self.root))
        out = L.status(self.root)
        self.assertTrue(out.startswith("VERDICT: DONE\n"))
        self.assertIn("DEFERRED FINDINGS: 1.", out)
        subprocess.run(["git", "add", "--", rel, ".quality/ledger.json"],
                       cwd=self.root, check=True)
        self.assertEqual(L.gate(self.root), (0, ""))

        # A later change: no code drops the finding, and the file owes a review.
        (self.root / rel).write_text("a later change\n")
        L.drop_stale(self.root, None)
        L.drop_stale(self.root.resolve(), [str((self.root / rel).resolve())])
        L.close_proposals(self.root, [], True)
        self.assertIn(fid, self.deferred())
        out = L.status(self.root)
        self.assertTrue(out.startswith("VERDICT: CONTINUE\n"))
        self.assertIn("RERUN a.test.ts:", out)

        # The first look of that review opens it again, with the same id.
        self.wave([])
        path = L.payload_path(self.root, finder, rel, "unverified")
        (item,) = json.loads(path.read_text())["findings"]
        self.assertEqual((item["id"], item["status"], item["summary"]),
                         (fid, "unverified", self.CITED["summary"]))
        self.assertIn("FIX a.test.ts: (round 1 of 3, 1 finding(s))", L.status(self.root))
        self.assertIn("refused a.test.ts: 1 payload(s) awaiting action",
                      L.record(self.root))
        self.assertIn(fid, L.known(self.root, rel, finder))

        self.resolve(path, fixed=True)
        self.assertEqual(self.deferred(), {})
        self.assertNotIn("DEFERRED FINDINGS", L.status(self.root))

    def test_an_upheld_rejection_settles_a_finding_that_is_open_again(self):
        rel = "a.test.ts"
        (fid,) = self.defer(self.last_round())
        L.record(self.root)
        self.wave([])
        path = L.payload_path(self.root, self.ALL[0], rel, "unverified")
        self.resolve(path)
        self.assertIn(fid, self.deferred())
        self.rule(path, upheld=True)
        self.assertEqual(self.deferred(), {})
        self.assertIn(fid, L.load_ledger(self.root)[rel]["findings"])
        self.assertIn("recorded 1 file(s)", L.record(self.root))

    def test_a_finding_can_be_deferred_again_when_the_next_review_has_no_round(self):
        rel = "a.test.ts"
        (fid,) = self.defer(self.last_round())
        L.record(self.root)
        for _ in range(3):
            self.wave([])
        path = L.payload_path(self.root, self.ALL[0], rel, "unverified")
        self.assertIn("LAST ROUND a.test.ts: (round 3 of 3, 1 finding(s))",
                      L.status(self.root))
        self.assertEqual(self.defer(path), [fid])
        self.assertEqual(self.deferred()[fid]["blob"],
                         L.worktree_blobs(self.root, [rel])[rel])
        self.assertIn("recorded 1 file(s)", L.record(self.root))

    def test_a_deferred_finding_counts_one_time_in_the_share(self):
        rel = self.add()
        for _ in range(2):
            self.wave([])
        path = self.wave([self.CITED] * 9 + [self.NO_RULE])
        self.defer(path)
        L.record(self.root)
        self.wave([])
        self.assertIn("ESCALATE RULES: 1 of 10", L.status(self.root))
        self.resolve(L.payload_path(self.root, self.ALL[0], rel, "unverified"),
                     fixed=True)
        self.assertIn("ESCALATE RULES: 1 of 10", L.status(self.root))

    def test_record_refuses_a_file_with_a_deferred_finding_that_no_payload_has(self):
        """The finder of the finding is not in the finder set now, so no look opens
        the finding again."""
        rel = self.add()
        self.write_ledger({rel: {"deferred": {"d1": {
            "agent": "a-finder-that-is-gone", "symbol": "f", "severity": "MINOR",
            "summary": self.CITED["summary"], "fix": "", "blob": "0" * 40}}}})
        self.wave([])
        self.assertIn("refused a.test.ts: 1 deferred finding(s) not settled at this"
                      " content — d1", L.record(self.root))

    def test_a_denied_finding_that_is_not_major_can_be_deferred_in_the_last_round(self):
        path = self.last_round()
        self.resolve(path)
        self.rule(path, upheld=False)
        self.assertIn("LAST ROUND a.test.ts:", L.status(self.root))
        self.defer(path)
        self.assertIn("RECORD a.test.ts:", L.status(self.root))

    def test_a_deferred_finding_and_an_upheld_rejection_give_a_clean_payload(self):
        self.add()
        for _ in range(2):
            self.wave([])
        path = self.wave([self.CITED, self.NO_RULE])
        first, second = [f["id"] for f in json.loads(path.read_text())["findings"]]
        L.resolve(self.root, path, json.loads(path.read_text()), set(), {second: "r"},
                  set(), {}, ISO, {first})
        self.assertIn("VERIFY a.test.ts:", L.status(self.root))
        L.rule(self.root, path, json.loads(path.read_text()), {second: "v"}, {}, {},
               "v", LATER)
        self.assertEqual(set(self.deferred()), {first})
        self.assertIn("recorded 1 file(s)", L.record(self.root))

    def test_defer_is_a_flag_of_the_resolve_command(self):
        path = self.last_round()
        (fid,) = [f["id"] for f in json.loads(path.read_text())["findings"]]
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(L.main(["resolve", str(path), "--defer", fid]), 0)
        self.assertIn("1 deferred to the next review of the file", out.getvalue())
        self.assertIn(fid, self.deferred())

    def test_escalate_is_refused_before_the_last_round(self):
        self.add()
        self.wave([self.CITED])
        with self.assertRaisesRegex(ValueError, "not in the last round"):
            L.escalate(self.root, "a.test.ts", ISO)

    def test_the_owner_can_reopen_an_escalated_file(self):
        self.last_round()
        L.escalate(self.root, "a.test.ts", ISO)
        L.reset_rounds(self.root, ["a.test.ts"])
        self.wave([])
        self.assertIn("RECORD a.test.ts:", L.status(self.root))

    def test_the_no_rule_share_escalates_at_the_limit_and_not_below_it(self):
        """10 findings is the floor and 10% is the limit: 1 of 10 escalates, 1 of 11
        does not, and 2 of 9 is too few findings to read a share from."""
        cases = [("at_the_limit", 9, 1, True), ("below_the_limit", 10, 1, False),
                 ("too_few_findings", 7, 2, False)]
        for name, cited, bare, expected in cases:
            with self.subTest(name):
                rel = self.add(f"{name}.test.ts")
                path = self.log(rel, "doc-slop-reviewer",
                                [self.CITED] * cited + [self.NO_RULE] * bare)
                out = L.status(self.root)
                self.assertEqual(
                    f"ESCALATE RULES: {bare} of {cited + bare} finding(s)" in out,
                    expected)
                self.assertEqual(out.startswith("VERDICT: ESCALATE\n"), expected)
                path.unlink()

    def test_a_finding_with_no_citation_at_all_counts_as_no_rule(self):
        """`log` refuses such a finding now. A payload from before that can have
        one, and the share must count it."""
        self.add()
        path = self.log("a.test.ts", "doc-slop-reviewer", [self.CITED] * 10)
        payload = json.loads(path.read_text())
        payload["findings"][-1].update(summary="a comment I do not like",
                                       basis="uncited")
        path.write_text(json.dumps(payload))
        self.assertIn("ESCALATE RULES: 1 of 10", L.status(self.root))

    def test_the_no_rule_share_comes_from_the_ledger_after_the_payloads_go(self):
        """The session fixed each finding and the payload is deleted. The share is
        the same, and it stays until the owner closes the findings with no rule."""
        self.add()
        path = self.log("a.test.ts", "doc-slop-reviewer",
                        [self.CITED] * 9 + [self.NO_RULE])
        before = L.status(self.root)
        self.resolve(path, fixed=True)
        self.assertFalse(path.exists())
        after = L.status(self.root)
        for out in (before, after):
            self.assertIn("ESCALATE RULES: 1 of 10 finding(s) (10%) cite no rule.", out)
        self.assertIn("Do not start a new batch", after)
        L.close_proposals(self.root, [], True)
        self.assertNotIn("ESCALATE RULES", L.status(self.root))

    def test_a_denied_finding_is_not_counted_twice_in_the_share(self):
        self.add()
        path = self.log("a.test.ts", "doc-slop-reviewer",
                        [self.CITED] * 9 + [self.NO_RULE])
        self.resolve(path)
        self.rule(path, upheld=False)
        self.assertIn("ESCALATE RULES: 1 of 10", L.status(self.root))


class BatchTests(RepoCase):
    def test_an_escalated_file_goes_to_the_senior_tier(self):
        self.add("a.test.ts")
        self.add("b.test.ts")
        for rel, escalate in (("a.test.ts", False), ("b.test.ts", True)):
            path = self.log(rel, "doc-slop-reviewer", [{"summary": "NO RULE: s"}])
            payload = json.loads(path.read_text())
            fid = payload["findings"][0]["id"]
            L.resolve(self.root, path, payload, set(), {fid: "r"},
                      {fid} if escalate else set(), {}, ISO)
        lines = L.batches(self.root).splitlines()
        self.assertEqual(len(lines), 2)
        self.assertTrue(lines[0].startswith("middle\t"))
        self.assertIn("a.test.ts", lines[0])
        self.assertTrue(lines[1].startswith("senior\t"))
        self.assertIn("b.test.ts", lines[1])

    def test_one_escalated_finding_lifts_the_whole_file(self):
        """Tiering is per file, not per payload: a verifier reads the file once."""
        self.add()
        for agent, escalate in (("doc-slop-reviewer", False),
                                ("code-smell-nitpicker", True)):
            path = self.log("a.test.ts", agent, [{"summary": "NO RULE: s"}])
            payload = json.loads(path.read_text())
            fid = payload["findings"][0]["id"]
            L.resolve(self.root, path, payload, set(), {fid: "r"},
                      {fid} if escalate else set(), {}, ISO)
        lines = L.batches(self.root).splitlines()
        self.assertEqual(len(lines), 1)
        self.assertTrue(lines[0].startswith("senior\t"))
        self.assertEqual(len(lines[0].split("\t")[1].split()), 2)

    def test_batches_are_chunked_by_file(self):
        for i in range(L.BATCH_FILES + 1):
            rel = self.add(f"f{i}.test.ts")
            path = self.log(rel, "doc-slop-reviewer", [{"summary": "NO RULE: s"}])
            payload = json.loads(path.read_text())
            L.resolve(self.root, path, payload, set(),
                      {payload["findings"][0]["id"]: "r"}, set(), {}, ISO)
        lines = L.batches(self.root).splitlines()
        self.assertEqual(len(lines), 2)
        self.assertEqual(len(lines[0].split("\t")[1].split()), L.BATCH_FILES)
        self.assertEqual(len(lines[1].split("\t")[1].split()), 1)

    def test_nothing_awaiting_a_verifier_produces_no_batches(self):
        self.add()
        self.log("a.test.ts", "doc-slop-reviewer", [])
        self.assertEqual(L.batches(self.root), "")


class GateTests(RepoCase):
    MODE = "enforce"

    def seed(self, rel="a.test.ts"):
        """A file staged and recorded as reviewed at exactly that content."""
        self.add(rel)
        self.stage_ledger({rel: {"blob": L.write_blob(self.root, rel),
                                 "findings": {}}})

    def test_an_unreviewed_file_blocks(self):
        self.add()
        code, out = L.gate(self.root)
        self.assertEqual(code, 1)
        self.assertIn("[unreviewed]", out)
        self.assertIn("a.test.ts", out)

    def test_a_reviewed_file_at_the_same_content_passes(self):
        self.seed()
        self.assertEqual(L.gate(self.root), (0, ""))

    def test_one_changed_line_blocks_again(self):
        self.seed()
        (self.root / "a.test.ts").write_text("changed\n")
        subprocess.run(["git", "add", "--", "a.test.ts"], cwd=self.root, check=True)
        self.assertEqual(L.gate(self.root)[0], 1)

    def test_an_untouched_file_is_still_checked(self):
        """Freshness is repo-wide: a file that changed and then stopped being touched
        is exactly the one a staged-set check never asks about again."""
        self.seed()
        self.add("b.test.ts")
        self.stage_ledger({"a.test.ts": {"blob": L.write_blob(self.root, "a.test.ts"),
                                         "findings": {}}})
        code, out = L.gate(self.root)
        self.assertEqual(code, 1)
        self.assertIn("b.test.ts", out)

    def test_an_open_payload_blocks(self):
        self.seed()
        self.log("a.test.ts", "doc-slop-reviewer", [{"summary": "NO RULE: s"}])
        code, out = L.gate(self.root)
        self.assertEqual(code, 1)
        self.assertIn("[open-round]", out)

    def test_an_unstaged_ledger_blocks(self):
        """The review lives in the commit or it does not live at all."""
        self.seed()
        self.write_ledger({"a.test.ts": {"blob": "other", "findings": {}}})
        code, out = L.gate(self.root)
        self.assertEqual(code, 1)
        self.assertIn("[ledger-unstaged]", out)

    def test_only_the_staged_ledger_counts(self):
        """A review written to disk but left out of the commit does not clear it."""
        self.add()
        self.write_ledger({"a.test.ts": {"blob": L.write_blob(self.root, "a.test.ts"),
                                         "findings": {}}})
        self.assertIn("[unreviewed]", L.gate(self.root)[1])

    def test_upheld_rejections_do_not_block(self):
        """A ruled rejection is settled debt; only unreviewed content blocks."""
        self.add()
        self.stage_ledger({"a.test.ts": {
            "blob": L.write_blob(self.root, "a.test.ts"),
            "findings": {"id-1": {"summary": "s", "severity": "MAJOR"}}}})
        self.assertEqual(L.gate(self.root), (0, ""))

    def test_advisory_mode_reports_without_blocking(self):
        (self.root / ".quality" / "gate.json").write_text(json.dumps({
            "mode": "warn", "scope": ["**/*.test.ts"], "finders": FINDERS}))
        self.add()
        code, out = L.gate(self.root)
        self.assertEqual(code, 0)
        self.assertIn("advisory only", out)


class CliTests(RepoCase):
    def run_cli(self, *argv) -> tuple[int, str]:
        out = io.StringIO()
        cwd = os.getcwd()
        os.chdir(self.root)
        try:
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
                code = L.main(list(argv))
        finally:
            os.chdir(cwd)
        return code, out.getvalue()

    def test_a_finding_travels_from_finder_to_ledger_and_clears_the_gate(self):
        self.add()
        source = self.root / "findings.json"
        source.write_text(json.dumps({"findings": [
            {"summary": "NO RULE: clock read in a fixture", "symbol": "setup()",
             "severity": "MAJOR", "lines": [[1, 1]]}]}))
        code, out = self.run_cli("log", "a.test.ts", "--agent", "doc-slop-reviewer",
                                 "--findings", str(source))
        self.assertEqual(code, 0)
        self.assertIn("1 MAJOR", out)
        self.assertFalse(source.exists(), "the input is consumed, not left to re-log")

        code, out = self.run_cli("looks")
        self.assertEqual(code, 0)
        self.assertIn("a.test.ts\tdoc-slop-reviewer\tlook 2 of 5\n", out)
        source.write_text(json.dumps({"findings": []}))
        self.assertIn("look 2 of 5, 0 new finding(s)",
                      self.run_cli("log", "a.test.ts", "--agent", "doc-slop-reviewer",
                                   "--findings", str(source))[1])

        path = L.payload_path(self.root, "doc-slop-reviewer", "a.test.ts",
                              "unverified")
        fid = json.loads(path.read_text())["findings"][0]["id"]
        self.assertEqual(self.run_cli("show", "--id", fid)[0], 0)
        self.assertEqual(
            self.run_cli("resolve", str(path), "--reject", f"{fid}=the fixture owns "
                         "the clock")[0], 0)
        self.assertTrue(self.run_cli("batches")[1].startswith("middle\t"))
        self.assertEqual(
            self.run_cli("rule", str(path), "--verifier", "middle-swarm-verifier",
                         "--uphold", f"{fid}=agreed, the fixture owns it")[0], 0)
        self.assertIn(fid, L.load_ledger(self.root)["a.test.ts"]["findings"])
        self.assertIn("do not report these again",
                      self.run_cli("known", "--file", "a.test.ts")[1])

        for agent in ("code-smell-nitpicker", "test-param-enforcer",
                      "doc-slop-reviewer"):
            self.log("a.test.ts", agent, [])
        self.assertIn("recorded 1 file(s)", self.run_cli("record")[1])
        self.assertEqual(self.run_cli("plan")[1], "")
        subprocess.run(["git", "add", "--", ".quality/ledger.json"],
                       cwd=self.root, check=True)
        self.assertEqual(self.run_cli("gate")[0], 0)

    def test_errors_report_and_exit_nonzero(self):
        cases = [("missing_payload", ("resolve", "nope.unverified"),
                  "not an existing"),
                 ("bad_pair", ("rule", "nope.unverified", "--verifier", "v",
                               "--uphold", "no-equals"), "not an existing"),
                 ("unknown_id", ("show", "--id", "nope"), "no finding")]
        for name, argv, message in cases:
            with self.subTest(name):
                code, out = self.run_cli(*argv)
                self.assertEqual(code, 1)
                self.assertIn(message, out)

    def test_a_target_in_another_repo_anchors_on_that_repo(self):
        """A dispatched finder inherits the parent session's cwd, not the repo it reviews.

        Anchoring on cwd wrote the payload into the neighbouring repo under a mangled
        absolute name, where `record` never sees it — the file simply stays one finder
        short of its set with nothing on disk to say why.
        """
        self.add()
        with tempfile.TemporaryDirectory() as elsewhere:
            neighbour = make_repo(Path(elsewhere))
            source = neighbour / "findings.json"
            source.write_text(json.dumps({"findings": []}), encoding="utf-8")
            cwd = os.getcwd()
            os.chdir(neighbour)
            try:
                with contextlib.redirect_stdout(io.StringIO()):
                    code = L.main(["log", str(self.root / "a.test.ts"),
                                   "--agent", "doc-slop-reviewer",
                                   "--findings", str(source)])
            finally:
                os.chdir(cwd)
            self.assertEqual(code, 0)
            self.assertFalse((neighbour / L.SWARM_DIR).exists(),
                             "the payload belongs to the repo under review")
        self.assertTrue(L.payload_path(self.root, "doc-slop-reviewer", "a.test.ts",
                                       "verified").is_file())

    def test_a_verifier_can_propose_a_rule_while_upholding(self):
        self.add()
        path = self.log("a.test.ts", "doc-slop-reviewer", [{"summary": "NO RULE: s"}])
        fid = json.loads(path.read_text())["findings"][0]["id"]
        L.resolve(self.root, path, json.loads(path.read_text()), set(), {fid: "r"}, set(), {}, ISO)
        code, _ = self.run_cli("rule", str(path), "--verifier", "v",
                               "--uphold", f"{fid}=agreed",
                               "--rule", f"{fid}=never read the clock in a fixture")
        self.assertEqual(code, 0)
        self.assertEqual(
            L.load_ledger(self.root)["a.test.ts"]["findings"][fid]["rule"],
            "never read the clock in a fixture")


if __name__ == "__main__":
    unittest.main(verbosity=2)
