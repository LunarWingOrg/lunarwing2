"""WI#741: the open-MR review helper (docs/reviews/tools/review.py).

The helper is what a review run reads first, on whatever harness runs it. Three
things failed silently before and are pinned here: a default target that is a
release behind, a fresh checkout without a state file, and a prefix sequence
that ended at ZZ.

WI#1345 adds the idle-time phase and the inventory boundary in front of it
(WI#1348): an eligible MR or a sibling target on a later page must never read
as an empty queue.
"""

import argparse
import contextlib
import importlib.util
import io
import json
import pathlib
import shlex
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parents[2]
TOOL = ROOT / "docs" / "reviews" / "tools" / "review.py"
TARGET = "rel/1.0"


def load_tool():
    spec = importlib.util.spec_from_file_location("review_tool_under_test", TOOL)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def run_tool(*args):
    # A scrubbed environment: a session that exported GITLAB_TOKEN_FILE or
    # REVIEW_TARGET, as the runbook tells it to, must not change what the
    # tool does under test (review AEW-2 on !2514).
    return subprocess.run(
        [sys.executable, str(TOOL), *args], capture_output=True, text=True, timeout=60, check=False,
        env={"PATH": "/usr/bin:/bin:/usr/local/bin"},
    )


def mr(iid, target="master", draft=False):
    return {"iid": iid, "target_branch": target, "draft": draft, "source_branch": f"agent/wi{iid}",
            "title": f"WI #{iid}: x", "author": {"username": "agent"}, "sha": "b" * 40,
            "updated_at": "2026-11-17T00:00:00Z"}


def paged_api(rows, fail_page=None, on_page=None):
    """A stand-in for review.py's Api that serves `rows` page by page, as GitLab does.

    A full page means "there may be more"; `fail_page` makes that page fail the way
    review.py's own `die` fails, so nothing downstream ever sees a partial list.
    """

    class FakeApi:
        def __init__(self, url=None, project=None):
            self.pages = []

        def branch_commit(self, name):
            dates = {TARGET: "2026-11-16T00:00:00+00:00", "master": "2026-11-17T00:00:00+00:00"}
            return {"id": "a" * 40, "committed_date": dates.get(name, "2026-11-17T00:00:00+00:00")}

        def get(self, path, **params):
            if path != "/merge_requests":
                return {"iid": int(path.rsplit("/", 1)[1]), "sha": "b" * 40,
                        "detailed_merge_status": "mergeable", "head_pipeline": None}
            page, per_page = params.get("page", 1), params.get("per_page", 20)
            self.pages.append(page)
            if page == fail_page:
                sys.exit(1)
            if on_page:
                on_page(page)
            return rows[(page - 1) * per_page:page * per_page]

    return FakeApi


def write_state(path, **extra):
    state = {"last_run": 898, "next_prefix": "AA", "mrs": {}, "runs": [],
             "target_heads": {}, "previous_reports": []}
    state.update(extra)
    pathlib.Path(path).write_text(json.dumps(state))
    return state


def call(tool, func, api, state, **options):
    """Run one subcommand in process against `api`; return (exit code, stdout, stderr)."""
    defaults = {"url": "https://example.invalid", "project": "p/p", "state": str(state),
                "target": TARGET, "json": False, "minutes": 15, "until": None, "scope": None,
                "close": None, "item": None, "cutoff": None, "phase": None}
    args = argparse.Namespace(**{**defaults, **options})
    out, err = io.StringIO(), io.StringIO()
    code = 0
    with mock.patch.object(tool, "Api", api), mock.patch.dict("os.environ", {"REVIEW_CUTOFF": ""}):
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                func(args)
            except SystemExit as exit_code:
                code = exit_code.code
    return code, out.getvalue(), err.getvalue()


@unittest.skipUnless(TOOL.is_file(), "docs/reviews/tools/review.py is not in this tree (a partial export)")
class ReviewToolTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tool = load_tool()

    def test_prefix_sequence_continues_past_two_letters(self):
        cases = {
            "AA": "AB", "AZ": "BA", "ZY": "ZZ", "ZZ": "AAA",
            "AAA": "AAB", "AES": "AET", "AEZ": "AFA", "AZZ": "BAA", "ZZZ": "AAAA",
        }
        for current, expected in cases.items():
            with self.subTest(current=current):
                self.assertEqual(self.tool.next_prefix(current), expected)

    def test_prefix_sequence_never_repeats(self):
        seen, current = set(), "ZX"
        for _ in range(60):
            self.assertNotIn(current, seen)
            seen.add(current)
            current = self.tool.next_prefix(current)

    def test_malformed_prefix_is_refused(self):
        for bad in ("A", "", "aa", "A1", "A-", "ÄÄ", None, 12):
            with self.subTest(prefix=bad):
                with contextlib.redirect_stderr(io.StringIO()) as stderr:
                    with self.assertRaises(SystemExit) as raised:
                        self.tool.next_prefix(bad)
                self.assertEqual(raised.exception.code, 1)
                self.assertIn("two or more capital letters", stderr.getvalue())

    def test_default_target_is_a_release_branch_and_overridable(self):
        # The built-in default is only a fallback, but it is what a session that
        # "just runs the tool" gets, so it must name a release branch. It is read in
        # a child process with a scrubbed environment: §4.5 tells every session to
        # export REVIEW_TARGET, and reading the module in this process would see it.
        def target_with(env):
            result = subprocess.run(
                [sys.executable, "-B", "-c",
                 "import importlib.util, sys;"
                 "s = importlib.util.spec_from_file_location('t', sys.argv[1]);"
                 "m = importlib.util.module_from_spec(s); s.loader.exec_module(m);"
                 "print(m.TARGET_DEFAULT)", str(TOOL)],
                capture_output=True, text=True, timeout=60, check=False,
                env={"PATH": "/usr/bin:/bin:/usr/local/bin", **env},
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            return result.stdout.strip()

        self.assertRegex(target_with({}), r"^aragents/kimil00p/v\d+\.\d+\.\d+\.\d+$")
        self.assertEqual(target_with({"REVIEW_TARGET": "some/other/branch"}), "some/other/branch")

    def test_stale_target_is_named_by_open_merge_requests_elsewhere(self):
        target = "aragents/kimil00p/v2.1.8.0"
        others = [
            {"target_branch": "aragents/kimil00p/v2.2.0.0"},
            {"target_branch": "aragents/kimil00p/v2.2.0.0"},
            {"target_branch": "aragents/kimil00p/v2.2.0.0", "draft": True},
            # Any branch under the target's prefix is a reason to doubt the target,
            # not only another release branch (runbook §4.1).
            {"target_branch": "aragents/kimil00p/wi232-health-refresh"},
            {"target_branch": "master"},
        ]
        warnings = self.tool.target_warnings(
            target, "2026-11-16T00:00:00.000+00:00", "2026-11-16T12:00:00.000+00:00", others
        )
        self.assertEqual(len(warnings), 2, warnings)
        self.assertIn("2 open non-draft MR(s) target aragents/kimil00p/v2.2.0.0", warnings[0])
        self.assertIn(target, warnings[0])
        self.assertIn("1 open non-draft MR(s) target aragents/kimil00p/wi232-health-refresh", warnings[1])

    def test_stale_target_is_named_by_the_age_of_its_head(self):
        target = "aragents/kimil00p/v2.1.8.0"
        old, new = "2026-11-06T10:00:00.000+00:00", "2026-11-17T01:58:00.000+00:00"
        warnings = self.tool.target_warnings(target, old, new, [])
        self.assertEqual(len(warnings), 1, warnings)
        self.assertIn("10 days older than master's", warnings[0])
        # A live target is quiet: a few days behind master, MRs only on master or as drafts.
        quiet = self.tool.target_warnings(
            "aragents/kimil00p/v2.2.0.0", "2026-11-14T00:00:00+00:00", new,
            [{"target_branch": "master"}, {"target_branch": "aragents/kimil00p/v2.2.1.0", "draft": True}],
        )
        self.assertEqual(quiet, [])
        # Dates the API did not give are no reason to fail or to warn.
        self.assertEqual(self.tool.target_warnings(target, None, new, []), [])
        # A target without a slash has no release family to compare the other MRs with.
        self.assertEqual(self.tool.target_warnings("master", new, new, [{"target_branch": "x/y"}]), [])

    def test_init_creates_the_state_file_once(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "open-mr-review-state.json"
            first = run_tool("--state", str(state), "init")
            self.assertEqual(first.returncode, 0, first.stderr)
            self.assertEqual(
                json.loads(state.read_text()),
                {"last_run": 0, "next_prefix": "AA", "mrs": {}, "runs": [],
                 "target_heads": {}, "previous_reports": []},
            )
            prefix = run_tool("--state", str(state), "prefix", "3")
            self.assertEqual(prefix.stdout.strip(), "AA AB AC", prefix.stderr)
            # A state file holds every review's record: init must never replace one.
            state.write_text(json.dumps({"last_run": 458, "next_prefix": "AES", "mrs": {"1": {}}}))
            second = run_tool("--state", str(state), "init")
            self.assertEqual(second.returncode, 3, second.stdout)
            self.assertIn("never overwrites", second.stderr)
            self.assertEqual(json.loads(state.read_text())["last_run"], 458)

    def test_a_missing_state_file_names_the_way_out(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "absent.json"
            fragment = pathlib.Path(temporary) / "fragment.json"
            fragment.write_text(json.dumps({"last_run": 1}))
            for args in (("prefix",), ("merge-state", str(fragment), "--force"),
                         ("note-id", "1", "2")):
                with self.subTest(command=args[0]):
                    result = run_tool("--state", str(state), *args)
                    self.assertEqual(result.returncode, 1, result.stdout)
                    self.assertIn("review.py init", result.stderr)
                    self.assertFalse(state.exists())

    def test_post_record_checks_the_state_file_before_it_posts(self):
        # A posted note cannot be taken back, so `post --record` must refuse a
        # missing state file before the API is touched: no token is set here, and
        # the tool must fail on the state file, not on the missing token.
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "absent.json"
            note = pathlib.Path(temporary) / "note.md"
            note.write_text("## review\n")
            result = run_tool("--state", str(state), "post", "1", str(note),
                              "--head", "a" * 9, "--record")
            self.assertEqual(result.returncode, 1, result.stdout)
            self.assertIn("review.py init", result.stderr)
            self.assertNotIn("set GITLAB_TOKEN", result.stderr)
            self.assertFalse(state.exists())

    def test_status_on_a_missing_state_file_runs_and_names_it(self):
        # `status` is the first command of a run and a fresh checkout has no state
        # file: it lists every open MR as NEW and warns, instead of refusing.
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "absent.json"

            code, out, err = call(self.tool, self.tool.cmd_status, paged_api([mr(7, TARGET)]), state)
            self.assertEqual(code, 0, err)
            self.assertIn("state file not found", out)
            self.assertIn("review.py init", out)
            self.assertIn("to review: !7", out)
            self.assertFalse(state.exists())

    def test_the_first_run_after_init_merges_without_force(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            fragment = pathlib.Path(temporary) / "fragment.json"
            self.assertEqual(run_tool("--state", str(state), "init").returncode, 0)
            fragment.write_text(json.dumps({
                "last_run": 1, "next_prefix": "AB", "target_head": "a0e1d43b9",
                "mrs": {"7": {"item": "WI#741", "prefix": "AA", "posted_note_ids": [5]}},
                "runs_entry": {"run": 1},
            }))
            merged = run_tool("--state", str(state), "merge-state", str(fragment))
            self.assertEqual(merged.returncode, 0, merged.stderr)
            result = json.loads(state.read_text())
            self.assertEqual((result["last_run"], result["next_prefix"]), (1, "AB"))
            self.assertEqual(result["mrs"]["7"]["item"], "WI#741")
            self.assertEqual(result["target_heads"], {"run1": "a0e1d43b9"})
            again = run_tool("--state", str(state), "merge-state", str(fragment))
            self.assertEqual(again.returncode, 3, again.stdout)

    # ------------------------------------------------------------ WI#1345 / WI#1348

    def test_an_mr_that_shifts_between_pages_is_counted_once(self):
        # An insertion can push the last MR of a page onto the next page too.
        pages = {1: [mr(1), mr(2)], 2: [mr(2), mr(3)], 3: [mr(4)]}

        class ShiftingApi:
            def __init__(self):
                self.pages = []

            def get(self, path, **params):
                self.pages.append(params["page"])
                return pages[params["page"]]

        api = ShiftingApi()
        self.assertEqual([m["iid"] for m in self.tool.open_mrs_all(api, per_page=2)], [1, 2, 3, 4])
        self.assertEqual(api.pages, [1, 2, 3] * 2)
        # A list that never ends is not an inventory: it fails instead of returning.
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as raised:
            self.tool.open_mrs_all(ShiftingApi(), per_page=2, max_pages=1)
        self.assertEqual(raised.exception.code, 1)

    def test_a_closure_can_pull_an_unread_mr_onto_the_previous_page(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            for command, as_json in ((self.tool.cmd_status, False), (self.tool.cmd_status, True),
                                     (self.tool.cmd_idle, False)):
                with self.subTest(command=command.__name__, json=as_json):
                    original = write_state(state)
                    rows = [mr(i) for i in range(101, 1, -1)] + [mr(1, TARGET)]

                    def close_first(page):
                        if page == 2 and rows[0]["iid"] == 101:
                            rows.pop(0)  # !1 is now row 100; page two is empty.

                    api = paged_api(rows, on_page=close_first)
                    code, out, err = call(self.tool, command, api, state, json=as_json)
                    self.assertEqual(code, 1, err)
                    self.assertIn("inventory changed", err)
                    self.assertEqual(out, "")
                    self.assertEqual(json.loads(state.read_text()), original)
                    # A fresh attempt on the stable list sees the still-open MR.
                    code, out, err = call(self.tool, self.tool.cmd_idle, api, state)
                    self.assertEqual(code, 3, out)
                    self.assertIn("!1 is NEW or CHANGED", err)

    def test_inventory_rechecks_target_draft_and_head_even_when_ids_match(self):
        for change in ({"target_branch": TARGET}, {"draft": True}, {"work_in_progress": True},
                       {"sha": "c" * 40}):
            with self.subTest(change=change):
                rows = [mr(1), mr(2)]

                def change_first(page):
                    if page == 2:
                        rows[0].update(change)

                api = paged_api(rows, on_page=change_first)()
                with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as raised:
                    self.tool.open_mrs_all(api, per_page=1)
                self.assertEqual(raised.exception.code, 1)

    def test_status_reads_an_eligible_mr_from_a_second_page(self):
        # 100 MRs against master fill page one; the only in-scope MR and the only
        # sibling-target MR sit on page two.
        rows = [mr(i) for i in range(1, 101)] + [mr(101, TARGET), mr(102, "rel/0.9")]
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            write_state(state)
            code, out, _ = call(self.tool, self.tool.cmd_status, paged_api(rows), state)
            self.assertEqual(code, 0, out)
            self.assertIn("to review: !101", out)
            self.assertIn("1 open non-draft MR(s) target rel/0.9", out)
            code, out, _ = call(self.tool, self.tool.cmd_status, paged_api(rows), state, json=True)
            self.assertEqual([r["iid"] for r in json.loads(out)["mrs"]], [101])
            self.assertEqual(len(json.loads(out)["warnings"]), 1)

    def test_a_full_page_requires_an_empty_second_page_on_each_pass(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            write_state(state)
            for count, expected in ((99, [1]), (100, [1, 2, 1, 2])):
                with self.subTest(count=count):
                    pages = []
                    api = paged_api([mr(i) for i in range(1, count + 1)], on_page=pages.append)
                    code, out, err = call(self.tool, self.tool.cmd_status, api, state)
                    self.assertEqual(code, 0, err)
                    self.assertIn("to review: none  (open against target: 0)", out)
                    self.assertEqual(pages, expected)

    def test_a_failed_later_page_never_authorizes_an_empty_queue(self):
        rows = [mr(i) for i in range(1, 201)]
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            write_state(state)
            for command, as_json in ((self.tool.cmd_status, False), (self.tool.cmd_status, True),
                                     (self.tool.cmd_idle, False)):
                with self.subTest(command=command.__name__, json=as_json):
                    code, out, _ = call(self.tool, command, paged_api(rows, fail_page=2), state, json=as_json)
                    self.assertEqual(code, 1, out)
                    self.assertEqual(out, "")
                    self.assertFalse(json.loads(state.read_text()).get("idle"))

    def test_idle_preserves_a_ci_note_recorded_during_inventory(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            write_state(state, mrs={"7": {"head_sha": "b" * 40, "posted_note_ids": [40]}})

            def add_note(page):
                self.tool.record_note(state, 7, 41, "2027-01-02T00:30:00Z")
                self.tool.record_note(state, 8, 42, "2027-01-02T00:30:01Z")

            api = paged_api([mr(7, TARGET)], on_page=add_note)
            code, _, err = call(self.tool, self.tool.cmd_idle, api, state)
            self.assertEqual(code, 0, err)
            saved = json.loads(state.read_text())
            self.assertEqual(saved["mrs"]["7"]["posted_note_ids"], [40, 41])
            self.assertEqual(saved["mrs"]["8"]["posted_note_ids"], [42])
            self.assertEqual(saved["idle"][0]["run"], 899)

    def test_only_one_interleaved_idle_open_succeeds(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            write_state(state)

            def open_first(page):
                code, _, err = call(self.tool, self.tool.cmd_idle, paged_api([]), state, scope="docs")
                self.assertEqual(code, 0, err)

            api = paged_api([], on_page=open_first)
            code, out, err = call(self.tool, self.tool.cmd_idle, api, state, scope="ci")
            self.assertEqual(code, 3, err)
            self.assertNotIn("idle phase open:", out)
            self.assertEqual([p["scope"] for p in json.loads(state.read_text())["idle"]], ["docs"])

    def test_idle_refuses_if_the_reviewed_head_or_run_changed_during_inventory(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            fragment = pathlib.Path(temporary) / "fragment.json"
            fragment.write_text(json.dumps({"last_run": 899}))

            def review_head(page):
                self.tool.record_note(state, 7, 42, "2027-01-02T00:30:00Z", "c" * 40)

            def merge_run(page):
                code, _, err = call(self.tool, self.tool.cmd_merge_state, None, state,
                                    fragment=fragment, force=False, dry_run=False)
                self.assertEqual(code, 0, err)

            for update in (review_head, merge_run):
                with self.subTest(update=update.__name__):
                    write_state(state, mrs={"7": {"head_sha": "b" * 40}})
                    api = paged_api([mr(7, TARGET)], on_page=update)
                    code, _, err = call(self.tool, self.tool.cmd_idle, api, state)
                    self.assertEqual(code, 3, err)
                    self.assertNotIn("idle", json.loads(state.read_text()))

    def test_idle_refuses_while_an_mr_is_new_or_changed(self):
        rows = [mr(7, TARGET)]
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            write_state(state)
            code, _, err = call(self.tool, self.tool.cmd_idle, paged_api(rows), state)
            self.assertEqual(code, 3, err)
            self.assertIn("!7 is NEW or CHANGED", err)
            self.assertNotIn("idle", json.loads(state.read_text()))
            # The same MR with its reviewed head recorded is UNCHANGED: the gate opens.
            write_state(state, mrs={"7": {"head_sha": "b" * 40}})
            code, out, err = call(self.tool, self.tool.cmd_idle, paged_api(rows), state)
            self.assertEqual(code, 0, err)
            self.assertIn("idle phase open: tooling", out)

    def test_status_surfaces_the_open_idle_phase(self):
        rows = [mr(7, TARGET)]
        future = self.tool.iso(self.tool.datetime.now(self.tool.timezone.utc)
                               + self.tool.timedelta(hours=1))
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            write_state(state, mrs={"7": {"head_sha": "b" * 40}},
                        idle=[{"id": "idle-20270102T002309Z", "run": 899, "scope": "items",
                               "start": "2027-01-02T00:23:09Z", "deadline": future}])
            code, out, _ = call(self.tool, self.tool.cmd_status, paged_api(rows), state)
            self.assertEqual(code, 0, out)
            self.assertIn("idle phase open: items (phase idle-20270102T002309Z, started "
                          "2027-01-02T00:23:09Z", out)
            self.assertIn(f"--phase idle-20270102T002309Z", out)
            code, out, _ = call(self.tool, self.tool.cmd_status, paged_api(rows), state, json=True)
            self.assertEqual(json.loads(out)["idle"]["scope"], "items")
            self.assertFalse(json.loads(out)["idle_expired"])
            # A live phase is already the next action: status does not offer a second one.
            self.assertIsNone(json.loads(out)["next_action"])
            # A closed phase is history: status does not show it as open.
            code, _, err = call(self.tool, self.tool.cmd_idle, paged_api(rows), state,
                                close="quiet: checked #1345", phase="idle-20270102T002309Z")
            self.assertEqual(code, 0, err)
            code, out, _ = call(self.tool, self.tool.cmd_status, paged_api(rows), state)
            self.assertNotIn("idle phase open", out)
            self.assertIsNone(json.loads(call(self.tool, self.tool.cmd_status, paged_api(rows), state,
                                              json=True)[1])["idle"])

    def test_idle_refuses_on_a_warning(self):
        rows = [mr(1), mr(2, "rel/0.9")]
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            write_state(state)
            code, _, err = call(self.tool, self.tool.cmd_idle, paged_api(rows), state)
            self.assertEqual(code, 3, err)
            self.assertIn("inventory is not trustworthy", err)
            self.assertIn("rel/0.9", err)

    def test_idle_opens_a_bounded_phase_and_close_records_the_outcome(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            write_state(state)
            code, out, err = call(self.tool, self.tool.cmd_idle, paged_api([]), state,
                                  scope="docs", minutes=20)
            self.assertEqual(code, 0, err)
            for expected in ("idle phase open: docs", "scope:", "bounds: read-only", "done:",
                             "output:", "deadline"):
                self.assertIn(expected, out)
            opened = json.loads(state.read_text())["idle"]
            self.assertEqual(len(opened), 1)
            self.assertEqual((opened[0]["scope"], opened[0]["run"]), ("docs", 899))
            self.assertGreater(opened[0]["deadline"], opened[0]["start"])
            # A second phase while one is open is refused: one phase at a time.
            code, _, err = call(self.tool, self.tool.cmd_idle, paged_api([]), state)
            self.assertEqual(code, 3, err)
            self.assertIn("already open", err)
            # Closing records the outcome and the items it touched.
            code, out, err = call(self.tool, self.tool.cmd_idle, paged_api([]), state,
                                  close="quiet check, nothing found", item=[1345], phase=opened[0]["id"])
            self.assertEqual(code, 0, err)
            closed = json.loads(state.read_text())["idle"][0]
            self.assertEqual(closed["outcome"], "quiet check, nothing found")
            self.assertEqual(closed["items"], [1345])
            self.assertIn("closed_at", closed)
            self.assertIn("idle phase closed: docs", out)

    def test_idle_rotates_scopes_and_honours_the_deadline(self):
        with tempfile.TemporaryDirectory() as temporary, \
                mock.patch.object(self.tool, "datetime", wraps=self.tool.datetime) as clock:
            state = pathlib.Path(temporary) / "state.json"
            write_state(state)
            api = paged_api([])
            clock.now.return_value = self.tool.parse_iso("2027-01-02T04:36:04Z")
            seen = []
            for _ in range(len(self.tool.IDLE_SCOPES) + 1):
                code, out, err = call(self.tool, self.tool.cmd_idle, api, state)
                self.assertEqual(code, 0, err)
                opened = json.loads(state.read_text())["idle"][-1]
                seen.append(opened["scope"])
                code, _, err = call(self.tool, self.tool.cmd_idle, api, state, phase=opened["id"],
                                    close="quiet: verified the references on #1345")
                self.assertEqual(code, 0, err)
                clock.now.return_value += self.tool.timedelta(minutes=35)
            self.assertEqual(seen[:len(self.tool.IDLE_SCOPES)], list(self.tool.IDLE_SCOPES))
            self.assertEqual(seen[-1], list(self.tool.IDLE_SCOPES)[0])
            for bad in ({"minutes": 0}, {"until": "soon"}):
                with self.subTest(bad=bad):
                    code, _, err = call(self.tool, self.tool.cmd_idle, api, state, **bad)
                    self.assertEqual(code, 1, err)
            # A refused phase is not recorded, so there is nothing to close.
            self.assertEqual(len(json.loads(state.read_text())["idle"]), len(seen))
            code, _, err = call(self.tool, self.tool.cmd_idle, api, state, close="x")
            self.assertEqual(code, 3, err)
            self.assertIn("no idle phase is open", err)

    def test_idle_checks_the_utc_deadline_after_inventory(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            start = self.tool.parse_iso("2027-01-02T00:23:09Z")
            cutoff = self.tool.parse_iso("2027-01-02T00:43:09Z")
            with mock.patch.object(self.tool, "datetime", wraps=self.tool.datetime) as clock:
                def reach_cutoff(page):
                    clock.now.return_value = cutoff

                for until in ("2027-01-02T00:43:08Z", "2027-01-02T01:43:09+01:00"):
                    with self.subTest(until=until):
                        original = write_state(state)
                        clock.now.return_value = start
                        api = paged_api([], on_page=reach_cutoff)
                        code, _, err = call(self.tool, self.tool.cmd_idle, api, state, until=until)
                        self.assertEqual(code, 3, err)
                        self.assertIn("--until", err)
                        self.assertEqual(json.loads(state.read_text()), original)

                clock.now.return_value = cutoff
                # Inside the 30-minute ceiling the --until is the deadline, in UTC.
                expected_until = "2027-01-02T00:51:09Z"
                for until in (expected_until, "2027-01-02T01:51:09+01:00", "2027-01-02T00:51:09"):
                    with self.subTest(until=until):
                        write_state(state)
                        code, _, err = call(self.tool, self.tool.cmd_idle, paged_api([]), state, until=until)
                        self.assertEqual(code, 0, err)
                        self.assertEqual(json.loads(state.read_text())["idle"][0]["deadline"], expected_until)
                # A far --until is capped: no single check takes the whole remaining window
                # (the run-898 fixture handed one task 208 minutes).
                write_state(state)
                far = call(self.tool, self.tool.cmd_idle, paged_api([]), state, until="2027-01-02T03:51:09Z",
                           cutoff="2027-01-02T01:13:09Z")
                self.assertEqual(far[0], 0, far[2])
                self.assertEqual(json.loads(state.read_text())["idle"][0]["deadline"], "2027-01-02T01:13:09Z")
                write_state(state)
                far = call(self.tool, self.tool.cmd_idle, paged_api([]), state, minutes=200)
                self.assertEqual(far[0], 0, far[2])
                self.assertEqual(json.loads(state.read_text())["idle"][0]["deadline"], "2027-01-02T01:13:09Z")

    # ---------------------------------------------------------------- WI#1345: the first quiet turn

    def test_status_offers_the_bounded_check_before_the_loop_waits(self):
        """Run 898/899: an empty queue used to end with `to review: none` and no next action."""
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            write_state(state)
            code, out, err = call(self.tool, self.tool.cmd_status, paged_api([]), state)
            self.assertEqual(code, 0, err)
            self.assertIn("to review: none", out)
            for expected in ("next action:", "idle --minutes 15 --scope tooling",
                             "question: Which statement of the runbook",
                             "start: docs/reviews/REVIEW-RUNBOOK.md",
                             "next check due:"):
                self.assertIn(expected, out)
            report = json.loads(call(self.tool, self.tool.cmd_status, paged_api([]), state, json=True)[1])
            offer = report["next_action"]
            self.assertEqual(offer["scope"], "tooling")
            self.assertEqual(offer["minutes"], 15)
            self.assertEqual(offer["question"], self.tool.IDLE_PROMPTS["tooling"][0])
            self.assertEqual(offer["start"], self.tool.IDLE_PROMPTS["tooling"][1])
            self.assertGreater(offer["next_due"], offer["deadline"])
            self.assertIsNone(offer["cutoff"])
            # status is read-only: offering a check opens nothing.
            self.assertNotIn("idle", json.loads(state.read_text()))

    def test_status_offers_nothing_while_the_review_comes_first(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            write_state(state)
            # An MR that is NEW: the review comes first.
            report = json.loads(call(self.tool, self.tool.cmd_status, paged_api([mr(7, TARGET)]), state,
                                     json=True)[1])
            self.assertEqual(report["mrs"][0]["status"], "NEW")
            self.assertIsNone(report["next_action"])
            # A warning (a sibling target) also returns control to the reviewer.
            report = json.loads(call(self.tool, self.tool.cmd_status, paged_api([mr(2, "rel/0.9")]), state,
                                     json=True)[1])
            self.assertTrue(report["warnings"])
            self.assertIsNone(report["next_action"])
            # A passed cutoff: the run is over, nothing is handed out.
            report = json.loads(call(self.tool, self.tool.cmd_status, paged_api([]), state, json=True,
                                     cutoff=self.tool.now_iso())[1])
            self.assertIsNone(report["next_action"])
            # A malformed cutoff is an argument error, not a silent offer.
            code, _, err = call(self.tool, self.tool.cmd_status, paged_api([]), state, cutoff="soon")
            self.assertEqual(code, 1, err)
            self.assertIn("not an ISO 8601 time", err)

    def test_idle_instructions_do_not_echo_private_url_components(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            original = write_state(state)
            for url in ("https://hidden@example.invalid", "https://example.invalid/?hidden",
                        "https://example.invalid/#hidden", "https://[hidden"):
                for command in (self.tool.cmd_status, self.tool.cmd_idle):
                    with self.subTest(command=command.__name__, url=url):
                        api = mock.Mock()
                        code, out, err = call(self.tool, command, api, state, url=url)
                        self.assertEqual(code, 1, err)
                        api.assert_not_called()
                        self.assertNotIn("hidden", out + err)
                        self.assertEqual(json.loads(state.read_text()), original)

    def test_the_offer_is_capped_at_the_active_cutoff_and_rotates(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            write_state(state)
            now = self.tool.datetime.now(self.tool.timezone.utc)
            cutoff = self.tool.iso(now + self.tool.timedelta(minutes=4))
            report = json.loads(call(self.tool, self.tool.cmd_status, paged_api([]), state, json=True,
                                     cutoff=cutoff)[1])
            offer = report["next_action"]
            self.assertEqual(offer["cutoff"], cutoff)
            self.assertEqual(offer["minutes"], 4)
            self.assertLessEqual(offer["deadline"], cutoff)
            self.assertEqual(offer["next_due"], cutoff)
            code, out, err = call(self.tool, self.tool.cmd_status, paged_api([]), state, cutoff=cutoff)
            self.assertEqual(code, 0, err)
            self.assertIn(f"--cutoff {cutoff} idle --minutes 4 --scope tooling", out)
            # The rotation follows the phases already recorded, so the offer moves on.
            write_state(state, idle=[{"id": "idle-1", "scope": "tooling", "closed_at": "2027-01-02T00:00:00Z",
                                     "outcome": "quiet"}])
            report = json.loads(call(self.tool, self.tool.cmd_status, paged_api([]), state, json=True)[1])
            self.assertEqual(report["next_action"]["scope"], "docs")

    def test_a_late_result_never_closes_a_newer_phase(self):
        """Run 898: a `tooling` close delivered after `docs` opened was assigned to `docs`."""
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            write_state(state)
            api = paged_api([])
            self.assertEqual(call(self.tool, self.tool.cmd_idle, api, state, scope="tooling")[0], 0)
            first = json.loads(state.read_text())["idle"][0]["id"]
            self.assertRegex(first, r"^idle-\d{8}T\d{6}Z$")
            # The first phase is recorded by the second opener as expired.
            phases = json.loads(state.read_text())["idle"]
            phases[0]["deadline"] = self.tool.iso(self.tool.datetime.now(self.tool.timezone.utc)
                                                 - self.tool.timedelta(hours=1))
            pathlib.Path(state).write_text(json.dumps({**json.loads(state.read_text()), "idle": phases}))
            self.assertEqual(call(self.tool, self.tool.cmd_idle, api, state, scope="docs")[0], 0)
            saved = json.loads(state.read_text())["idle"]
            second = saved[1]["id"]
            self.assertNotEqual(first, second)
            self.assertTrue(saved[0]["expired"])
            self.assertEqual(saved[0]["outcome"], "expired: the deadline passed without a close")
            # The late `tooling` result lands on `tooling`, never on `docs`, which stays open.
            code, out, err = call(self.tool, self.tool.cmd_idle, api, state, close="quiet: checked tooling",
                                  phase=first)
            self.assertEqual(code, 0, err)
            self.assertIn(f"phase {first}", out)
            saved = json.loads(state.read_text())["idle"]
            self.assertEqual(saved[0]["outcome"], "quiet: checked tooling")
            self.assertNotIn("expired", saved[0])
            self.assertNotIn("outcome", saved[1])
            self.assertEqual(self.tool.open_idle(json.loads(state.read_text()))["scope"], "docs")
            # An unknown id is refused too, and so is a bare close with no phase named.
            code, _, err = call(self.tool, self.tool.cmd_idle, api, state, close="quiet", phase="idle-nope")
            self.assertEqual(code, 3, err)
            self.assertIn("no idle phase has the id", err)
            code, _, err = call(self.tool, self.tool.cmd_idle, api, state, close="quiet: checked tooling")
            self.assertEqual(code, 3, err)
            self.assertIn("--phase", err)
            self.assertEqual(json.loads(state.read_text())["idle"], saved)
            # The genuine `docs` close with its id succeeds.
            code, out, err = call(self.tool, self.tool.cmd_idle, api, state, close="quiet: checked docs",
                                  phase=second)
            self.assertEqual(code, 0, err)
            self.assertIn(f"phase {second}", out)
            self.assertEqual(json.loads(state.read_text())["idle"][1]["outcome"], "quiet: checked docs")
            # Closing a closed phase again is refused: a late result never replaces it.
            code, _, err = call(self.tool, self.tool.cmd_idle, api, state, close="late", phase=second)
            self.assertEqual(code, 3, err)
            self.assertIn("was closed at", err)

    def test_two_phases_in_the_same_second_get_distinct_ids(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            write_state(state)
            now = self.tool.datetime.now(self.tool.timezone.utc)
            first = self.tool.new_phase_id([], now)
            self.assertRegex(first, r"^idle-\d{8}T\d{6}Z$")
            self.assertEqual(self.tool.new_phase_id([{"id": first}], now), f"{first}-2")
            self.assertEqual(self.tool.new_phase_id([{"id": first}, {"id": f"{first}-2"}], now),
                             f"{first}-3")
            self.assertEqual(self.tool.new_phase_id([{"id": first}], now + self.tool.timedelta(seconds=1)),
                             "idle-" + (now + self.tool.timedelta(seconds=1)).strftime("%Y%m%dT%H%M%SZ"))

    def test_a_close_needs_an_evidenced_outcome(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            write_state(state)
            api = paged_api([])
            self.assertEqual(call(self.tool, self.tool.cmd_idle, api, state)[0], 0)
            original = json.loads(state.read_text())
            phase = original["idle"][0]["id"]
            # An outcome with no source reference is refused and the phase stays open.
            for bare in ("looked around", "runbook 4.7 names a command that is gone",
                         "quiet", "quiet:   ", "unquiet", "nothing found", "no findings", "quiet: 2027",
                         "2027", "interrupted:", "expired:"):
                with self.subTest(bare=bare):
                    code, _, err = call(self.tool, self.tool.cmd_idle, api, state, close=bare, phase=phase)
                    self.assertEqual(code, 3, err)
                    self.assertIn("names no source", err)
            # An empty outcome was refused before this change and still is.
            code, _, err = call(self.tool, self.tool.cmd_idle, api, state, close="", phase=phase)
            self.assertEqual(code, 1, err)
            self.assertIn("--close needs what happened", err)
            self.assertEqual(json.loads(state.read_text()), original)
            # An evidenced quiet check is accepted, with or without an item.
            for outcome, item in (("quiet: checked runbook steps 4.1-4.7", None),
                                  ("quiet: 4.1-4.7 hold at review.py:388", None),
                                  ("nothing found in the runbook", None),
                                  ("nothing found in the runbook", [1345]),
                                  ("runbook 4.7 contradicts review.py:388", None),
                                  ("pipeline 123456 is red on master", None),
                                  ("see https://git.lunarwing.org/x", None),
                                  ("filed #1349", None)):
                with self.subTest(outcome=outcome):
                    state.write_text(json.dumps(original))
                    code, _, err = call(self.tool, self.tool.cmd_idle, api, state, phase=phase,
                                        close=outcome, item=item)
                    self.assertEqual(code, 0, err)
                    self.assertEqual(json.loads(state.read_text())["idle"][-1]["outcome"], outcome)

    def test_an_expired_phase_no_longer_blocks_later_checks(self):
        with tempfile.TemporaryDirectory() as temporary, \
                mock.patch.object(self.tool, "datetime", wraps=self.tool.datetime) as clock:
            clock.now.return_value = self.tool.parse_iso("2027-01-02T00:43:10Z")
            state = pathlib.Path(temporary) / "state.json"
            write_state(state, idle=[{"id": "idle-old", "run": 898, "scope": "items",
                                      "start": "2027-01-02T00:23:09Z", "deadline": "2027-01-02T00:43:09Z"}])
            api = paged_api([])
            # status names it as expired and still offers the next check.
            code, out, err = call(self.tool, self.tool.cmd_status, api, state)
            self.assertEqual(code, 0, err)
            self.assertIn("passed its deadline 2027-01-02T00:43:09Z", out)
            self.assertIn("next action:", out)
            report = json.loads(call(self.tool, self.tool.cmd_status, api, state, json=True)[1])
            self.assertTrue(report["idle_expired"])
            self.assertEqual(report["warnings"], [])
            self.assertEqual(report["next_action"]["scope"], "docs")
            # idle records the expiry and opens the next phase.
            code, out, err = call(self.tool, self.tool.cmd_idle, api, state)
            self.assertEqual(code, 0, err)
            saved = json.loads(state.read_text())["idle"]
            self.assertTrue(saved[0]["expired"])
            self.assertEqual(saved[0]["closed_at"], "2027-01-02T00:43:09Z")
            self.assertEqual(saved[1]["scope"], "docs")
            # A live phase still blocks: one phase at a time.
            code, _, err = call(self.tool, self.tool.cmd_idle, api, state)
            self.assertEqual(code, 3, err)
            self.assertIn("already open", err)
            self.assertIn("--phase " + saved[1]["id"], err)

    def test_a_hand_edited_ledger_cannot_break_a_read_only_status(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = pathlib.Path(temporary) / "state.json"
            write_state(state, idle=[{"id": "idle-x", "scope": "items", "deadline": "not a time"}])
            code, out, err = call(self.tool, self.tool.cmd_status, paged_api([]), state)
            self.assertEqual(code, 0, err)
            self.assertIn("idle phase open: items", out)
            # An unknown scope in the ledger does not crash the offer either.
            write_state(state, idle=[{"id": "idle-y", "scope": "gone", "closed_at": "2027-01-02T00:00:00Z"}])
            code, out, err = call(self.tool, self.tool.cmd_status, paged_api([]), state)
            self.assertEqual(code, 0, err)
            self.assertIn("next action:", out)


@unittest.skipUnless(TOOL.is_file(), "review.py missing from partial export")
class IdleCliTests(unittest.TestCase):
    """Replay printed commands in fresh processes, with no real API or review ledger."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.default = pathlib.Path(directory.name) / "default.json"
        self.state = self.default.with_name("reviewer's $state file.json")
        self.original = write_state(self.default, last_run=899)
        write_state(self.state, last_run=22)
        self.prefix = [str(TOOL), "--state", str(self.state), "--url", "https://example.invalid",
                       "--project", "p/demo", "--target", TARGET]

    def cli(self, argv, now="04:36:04", *, rows=(), env=None, expected=0):
        # Only the clock, API and default ledger are replaced. Exercise main()'s
        # actual parser and let each new process recover all history from disk.
        driver = """
import runpy, sys, json
tests = runpy.run_path(sys.argv[1])
tool = tests["load_tool"]()
tool.STATE_DEFAULT = sys.argv[2]
now = tool.parse_iso(sys.argv[3])
tool.Api = tests["paged_api"](json.loads(sys.argv[4]))
sys.argv = sys.argv[5:]
with tests["mock"].patch.object(tool, "datetime", wraps=tool.datetime) as clock:
    clock.now.return_value = now
    tool.main()
"""
        result = subprocess.run(
            [sys.executable, "-B", "-c", driver, __file__, str(self.default), f"2027-01-02T{now}Z",
             json.dumps(rows), *argv],
            env={"PATH": "/usr/bin:/bin:/usr/local/bin", **(env or {})},
            capture_output=True, text=True, timeout=30, check=False)
        self.assertEqual(result.returncode, expected, (result.stdout, result.stderr))
        return result.stdout if not expected else result.stderr

    def command(self, output, label):
        lines = [line for line in output.splitlines() if line.startswith(label)]
        self.assertEqual(len(lines), 1, output)
        return shlex.split(lines[0].removeprefix(label))

    def test_printed_open_and_close_round_trip_with_the_selected_context(self):
        prefix = [*self.prefix, "--cutoff", "2027-01-02T05:30:00Z"]
        text = self.cli([*prefix, "status"])
        argv = self.command(text, "next action: ")
        self.assertEqual(argv, [*prefix, "idle", "--minutes", "15", "--scope", "tooling"])
        report = json.loads(self.cli([*prefix, "status", "--json"]))
        self.assertEqual(report["next_action"]["argv"], argv)
        self.assertEqual(report["next_action"]["action"], shlex.join(argv))
        opened = self.cli(argv)
        phase = json.loads(self.state.read_text())["idle"][0]
        self.assertEqual(phase["run"], 23)
        close = self.command(opened, "close: ")
        self.assertEqual(close, [*prefix, "idle", "--phase", phase["id"], "--close", "<outcome>"])
        self.assertEqual(self.command(self.cli([*prefix, "status"]), "close: "), close)
        self.assertEqual(json.loads(self.cli([*prefix, "status", "--json"]))["idle"]["close_argv"], close)
        self.assertIn(shlex.join(close), self.cli(argv, expected=3))
        self.cli([*close[:-1], "quiet: checked the runbook"])
        self.assertIn("closed_at", json.loads(self.state.read_text())["idle"][0])
        self.assertEqual(json.loads(self.default.read_text()), self.original)

    def test_cutoff_from_environment_caps_the_offer_and_open_unless_overridden(self):
        env = {"REVIEW_CUTOFF": "2027-01-02T05:20:29+01:00", "GITLAB_PROJECT": "p/env",
               "REVIEW_TARGET": TARGET, "GITLAB_URL": "https://example.invalid"}
        prefix = [str(TOOL), "--state", str(self.state)]
        report = json.loads(self.cli([*prefix, "status", "--json"], "04:14:16", env=env))
        offer = report["next_action"]
        self.assertEqual(offer["deadline"], "2027-01-02T04:20:29Z")
        self.assertEqual(offer["minutes"], 7)
        self.assertEqual(offer["argv"][3:11], ["--url", env["GITLAB_URL"], "--project", "p/env",
                                               "--target", TARGET, "--cutoff", offer["deadline"]])
        self.assertIn("cutoff", self.cli([*prefix, "idle"], "04:20:29", env=env, expected=3))
        extended = [*prefix, "--cutoff", "2027-01-02T05:00:00Z", "status", "--json"]
        self.assertEqual(json.loads(self.cli(extended, "04:20:29", env=env))["next_action"]["minutes"], 15)
        self.cli(offer["argv"], "04:14:16")
        self.assertEqual(json.loads(self.state.read_text())["idle"][0]["deadline"], offer["deadline"])
        # Extending the run keeps the issued check short, then restores the full wait.
        current = json.loads(self.cli(extended, "04:15:00", env=env))["idle"]
        self.assertEqual(current["stop_at"], offer["deadline"])
        self.cli([*current["close_argv"][:-1], "quiet: checked the runbook"], "04:15:07")
        resumed = json.loads(self.cli(extended, "04:20:29", env=env))
        self.assertEqual(resumed["next_due"], "2027-01-02T04:40:29Z")
        self.assertIsNone(resumed["next_action"])

    def test_active_check_yields_to_review_and_shortening_without_rewriting_the_deadline(self):
        for known, expected in (({}, "NEW"), ({"7": {"head_sha": "c" * 40}}, "CHANGED")):
            with self.subTest(expected=expected):
                write_state(self.state, mrs=known)
                self.cli([*self.prefix, "idle"])
                original = self.state.read_bytes()
                shorter = [*self.prefix, "--cutoff", "2027-01-02T04:40:00Z", "status", "--json"]
                current = json.loads(self.cli(shorter, "04:37:00"))["idle"]
                self.assertEqual(current["stop_at"], "2027-01-02T04:40:00Z")
                self.assertEqual(current["deadline"], "2027-01-02T04:51:04Z")
                stopped = json.loads(self.cli(shorter, "04:40:00"))
                self.assertEqual(stopped["idle"]["close_argv"][-1], "interrupted: run cutoff reached")
                self.assertIsNone(stopped["next_action"])
                report = json.loads(self.cli(shorter, "04:38:00", rows=[mr(7, TARGET)]))
                self.assertEqual(report["mrs"][0]["status"], expected)
                self.assertIsNone(report["next_due"])
                self.assertIsNone(report["next_action"])
                self.assertEqual(self.state.read_bytes(), original)
                self.cli(report["idle"]["close_argv"], "04:38:00")
                self.assertEqual(json.loads(self.state.read_text())["idle"][0]["outcome"],
                                 "interrupted: review needed for !7")

    def test_wait_survives_restart_until_the_recorded_deadline_plus_twenty_minutes(self):
        status = [*self.prefix, "status", "--json"]
        offer = json.loads(self.cli(status))["next_action"]
        self.assertEqual(offer["next_due"], "2027-01-02T05:11:04Z")
        opened = self.cli(offer["argv"])
        self.cli(self.command(opened, "on watcher alert: "), "04:37:04")
        after_close = self.state.read_bytes()
        for before in ("04:37:05", "05:11:03"):
            report = json.loads(self.cli(status, before))
            self.assertIsNone(report["next_action"])
            self.assertEqual(report["next_due"], "2027-01-02T05:11:04Z")
            self.assertIn("wait until 2027-01-02T05:11:04Z", self.cli(status[:-1], before))
            self.assertIn("05:11:04Z", self.cli([*self.prefix, "idle"], before, expected=3))
        shortened = [*self.prefix, "--cutoff", "2027-01-02T05:00:00Z", "status", "--json"]
        self.assertEqual(json.loads(self.cli(shortened, "04:38:00"))["next_due"], "2027-01-02T05:00:00Z")
        self.assertIsNone(json.loads(self.cli(shortened, "05:00:00"))["next_action"])
        # An MR takes priority even in the wait interval.
        report = json.loads(self.cli(status, "04:38:00", rows=[mr(7, TARGET)]))
        self.assertEqual(report["mrs"][0]["status"], "NEW")
        self.assertIsNone(report["next_due"])
        self.assertIsNone(report["next_action"])
        self.assertEqual(self.state.read_bytes(), after_close)
        for due in ("05:11:04", "05:11:05"):
            self.state.write_bytes(after_close)
            offer = json.loads(self.cli(status, due))["next_action"]
            self.assertEqual(offer["scope"], "docs")
            self.cli(offer["argv"], due)
            second = json.loads(self.state.read_text())["idle"][1]["id"]
            late = [*self.prefix, "idle", "--close", "quiet: checked tooling"]
            self.assertIn("--phase", self.cli(late, due, expected=3))
            self.cli([*late, "--phase", json.loads(after_close)["idle"][0]["id"]], due, expected=3)
            self.cli([*self.prefix, "idle", "--phase", second, "--close", "quiet: checked docs"], due)
        self.state.write_text(json.dumps({**json.loads(after_close), "last_run": 23}))
        self.assertEqual(json.loads(self.cli(status, "04:37:05"))["next_action"]["scope"], "docs")
        self.cli([*self.prefix, "idle"], "04:37:05")

    def test_expiry_is_a_notice_with_an_executable_close(self):
        self.cli([*self.prefix, "idle"])
        at_deadline = "04:51:04"
        status = [*self.prefix, "status"]
        original = self.state.read_bytes()
        text = self.cli(status, at_deadline)
        self.assertIn("NOTICE:", text)
        self.assertNotIn("WARNING:", text)
        report = json.loads(self.cli([*status, "--json"], at_deadline))
        self.assertTrue(report["idle_expired"])
        self.assertEqual(report["warnings"], [])
        self.assertIsNone(report["next_action"])
        self.assertEqual(report["next_due"], "2027-01-02T05:11:04Z")
        self.cli([*self.prefix, "idle"], at_deadline, expected=3)
        due = json.loads(self.cli([*status, "--json"], "05:11:04"))
        self.assertTrue(due["idle_expired"])
        self.assertEqual(due["warnings"], [])
        self.assertEqual(due["next_action"]["scope"], "docs")
        blocked = json.loads(self.cli([*status, "--json"], "05:11:04", rows=[mr(2, "rel/0.9")]))
        self.assertTrue(blocked["idle_expired"])
        self.assertEqual(len(blocked["warnings"]), 1)
        self.assertIn("rel/0.9", blocked["warnings"][0])
        self.assertIsNone(blocked["next_action"])
        self.assertEqual(self.state.read_bytes(), original)
        close = self.command(text, "close: ")
        self.assertEqual(close, report["idle"]["close_argv"])
        self.assertEqual(close[-1], "expired: nothing recorded")
        self.cli(close, at_deadline)
        self.assertEqual(json.loads(self.state.read_text())["idle"][0]["outcome"], close[-1])

    def test_legacy_phase_can_be_closed_once_without_an_id(self):
        write_state(self.state, idle=[{"run": 899, "scope": "docs", "start": "2027-01-02T04:30:00Z",
                                       "deadline": "2027-01-02T04:45:00Z"}])
        close = self.command(self.cli([*self.prefix, "status"]), "close: ")
        self.assertNotIn("--phase", close)
        self.cli([*close[:-1], "interrupted: watcher alert on branch update"])
        self.cli([*close[:-1], "quiet: checked docs"], expected=3)


if __name__ == "__main__":
    unittest.main()
