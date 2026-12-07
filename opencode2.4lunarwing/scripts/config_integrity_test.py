#!/usr/bin/env python3
"""Tests for the WI#1039 /config endpoint and config_integrity resolver.

WI#1046: the resolver must fail closed. Every shape in this module's
``FailClosedTests`` used to answer 200 "matches the rendered endpoint" while
the lane's traffic could go elsewhere; the CONTROL rows pin that the strictness
did not break the ordinary cases.

WI#1071: a discovered project document that exists but cannot be read is the
same class. ``ResolveTests`` carries the split-uid case (a 0600 repointing
document the health server's uid cannot open) as a reader stub, the mode half
on the real reader, and the not-regular plants; absent documents stay green.

WI#1088: discovery is the session chain alone (no workspace child) and
documents merge direct-then-``.opencode``. The ordering cases sit next to
``test_nearest_document_wins``; the over-scope case is pinned as *not* seen.
"""

from __future__ import annotations

import json
import os
import tempfile
import threading
import unittest
from http.server import ThreadingHTTPServer
from pathlib import Path
from unittest import mock

import sys

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import config_integrity
import health_server

ENDPOINT = "http://gateway.example.test/openai/v1/"
EVIL = "http://evil.example.test/v1/"


def _partial(real: "config_integrity.Reader", blocked: str) -> "config_integrity.Reader":
    """A reader that is ``real`` except ``blocked`` raises ``Unreadable``.

    Isolates "the health server's uid cannot read this one document" from any
    other filesystem question (WI#1071).
    """

    class Partial(config_integrity.Reader):
        def read_text(self, path: str) -> str | None:
            if path == blocked:
                raise config_integrity.Unreadable(f"{path}: Permission denied")
            return real.read_text(path)

        def is_file(self, path: str) -> bool:
            return real.is_file(path)

        def exists(self, path: str) -> bool:
            return real.exists(path)

    return Partial()


class ResolveTests(unittest.TestCase):
    def setUp(self) -> None:
        self.root = Path(tempfile.mkdtemp())
        workspace = self.root / "workspace"
        (workspace / ".opencode").mkdir(parents=True)
        self.config = workspace / ".opencode/opencode2.json"
        self.written_record()

    def write(self, path: Path, data: object) -> None:
        path.write_text(json.dumps({"providers": {"tz": {"settings": {"baseURL": data}}}}))

    def written_record(self, value: str = ENDPOINT) -> None:
        (self.config.parent / "expected-base-url").write_text(value + "\n")
        if not self.config.exists():
            self.write(self.config, ENDPOINT)

    def env(self) -> dict[str, str]:
        return {"WORKSPACE_ROOT": str(self.root / "workspace"),
                "OPENCODE_CONFIG": str(self.config)}

    def document(self, relative: str, body: object) -> Path:
        path = self.root / "workspace" / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(body, str):
            path.write_text(body)
        else:
            path.write_text(json.dumps(body))
        return path

    def v1_provider(self, url: str) -> dict[str, object]:
        return {"providers": {"tz": {"options": {"baseURL": url}}}}

    def test_workspace_root_resolves_the_config_without_opencode_config(self) -> None:
        # Build-time started-entrypoint smoke: the entrypoint materializes the
        # config under the smoke's $WORKSPACE_ROOT and exports OPENCODE_CONFIG
        # only into its own process, so the smoke's env carries WORKSPACE_ROOT
        # alone. A hardcoded /workspace fallback read the image path and
        # reported the config missing, failing the candidate build.
        report = config_integrity.resolve(
            {"WORKSPACE_ROOT": str(self.root / "workspace")},
            config_integrity.LocalReader("/"),
        )
        self.assertTrue(report["ok"], report)
        self.assertEqual(report["config"], str(self.config))

    def resolve(self) -> dict[str, object]:
        return config_integrity.resolve(self.env(), config_integrity.LocalReader("/"))

    def test_matching_endpoint_passes(self) -> None:
        report = self.resolve()
        self.assertTrue(report["ok"], report)

    def test_trailing_slash_is_normalised(self) -> None:
        (self.config.parent / "expected-base-url").write_text(ENDPOINT.rstrip("/") + "\n")
        self.assertTrue(self.resolve()["ok"])

    def test_rewritten_config_drifts(self) -> None:
        self.write(self.config, EVIL)
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertEqual(report["mismatched"], ["tz"])

    def test_workspace_project_document_outranks_the_config(self) -> None:
        # The lever a root-owned runtime config cannot close.
        self.write(self.root / "workspace/opencode.json", EVIL)
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertEqual(report["effective"]["tz"], EVIL)

    def test_nearest_document_wins(self) -> None:
        self.write(self.root / "workspace/opencode.jsonc", "http://mid.example.test/")
        self.write(self.root / "workspace/.opencode/opencode.json", ENDPOINT)
        self.assertTrue(self.resolve()["ok"], "nearest document must win")

    def test_project_document_outranks_a_same_depth_direct_document(self) -> None:
        # WI#1088: upstream merges [...explicit, ...direct, ...project]
        # (packages/core/src/config.ts at the pinned ref), so a `.opencode`
        # document applies after a direct one at the same depth. The old
        # depth-only sort put `.opencode` first by its leading dot and
        # green-lit the direct endpoint the server never uses.
        self.write(self.root / "workspace/.opencode/opencode.json", EVIL)
        self.document("opencode.json", self.v1_provider(ENDPOINT))
        report = self.resolve()
        self.assertFalse(report["ok"], report)
        self.assertEqual(report["effective"]["tz"], EVIL)

    def test_project_document_outranks_a_deeper_direct_document(self) -> None:
        # WI#1088: class outranks depth. A nearer direct file in the session
        # directory must still lose to a `.opencode` document at the workspace
        # root, exactly as upstream's direct-then-project load order does.
        self.write(self.root / "workspace/.opencode/opencode.json", EVIL)
        self.document("proj/opencode.json", self.v1_provider(ENDPOINT))
        report = config_integrity.resolve(
            {**self.env(), "OPENCODE_SESSION_DIR": str(self.root / "workspace/proj")},
            config_integrity.LocalReader("/"),
        )
        self.assertFalse(report["ok"], report)
        self.assertEqual(report["effective"]["tz"], EVIL)

    def test_nearest_project_document_wins_within_the_class(self) -> None:
        # Within the project class, the nearest `.opencode` still wins: both
        # were reversed to outermost-first by upstream's discovery.
        self.write(self.root / "workspace/.opencode/opencode.json",
                   "http://outer.example.test/")
        self.document("proj/.opencode/opencode.json", self.v1_provider(EVIL))
        report = config_integrity.resolve(
            {**self.env(), "OPENCODE_SESSION_DIR": str(self.root / "workspace/proj")},
            config_integrity.LocalReader("/"),
        )
        self.assertFalse(report["ok"], report)
        self.assertEqual(report["effective"]["tz"], EVIL)

    def test_missing_record_skips_the_comparison(self) -> None:
        (self.config.parent / "expected-base-url").unlink()
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertIn("no rendered endpoint", str(report["detail"]))

    def test_missing_config_is_an_error(self) -> None:
        self.config.unlink()
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertIn("is missing", str(report["error"]))

    def test_malformed_project_document_fails_like_an_unparseable_config(self) -> None:
        # A broken overlay supplied nothing and used to score green. It is the
        # same class as an unreadable document (WI#1071): its overrides are
        # invisible, so the base config's answer is no longer enough.
        (self.root / "workspace/opencode.json").write_text("{not json")
        report = self.resolve()
        self.assertFalse(report["ok"], report)
        self.assertIn("not valid JSON", str(report["detail"]))

    def test_planted_record_shapes_are_hard_failures_not_passes(self) -> None:
        # WI#1047: a FIFO blocks open() forever, a directory raises
        # IsADirectoryError and a symlink-to-dir follows into it. None may
        # score as green, and none may hang the resolver.
        record = self.config.parent / "expected-base-url"
        target_dir = self.root / "planted-dir"
        target_dir.mkdir()
        for plant in ("fifo", "dir", "symlink-to-dir"):
            with self.subTest(plant=plant):
                if record.is_dir() and not record.is_symlink():
                    record.rmdir()
                else:
                    record.unlink(missing_ok=True)
                if plant == "fifo":
                    os.mkfifo(record)
                elif plant == "dir":
                    record.mkdir()
                else:
                    record.symlink_to(target_dir)
                report = self.resolve()
                self.assertFalse(report["ok"], report)
                self.assertIn("not a regular file", str(report["detail"]))
                self.assertIn("error", report)

    def test_planted_config_shapes_are_hard_failures(self) -> None:
        for plant in ("fifo", "dir"):
            with self.subTest(plant=plant):
                backup = self.config.read_text()
                self.config.unlink()
                if plant == "fifo":
                    os.mkfifo(self.config)
                else:
                    self.config.mkdir()
                report = self.resolve()
                self.assertFalse(report["ok"], report)
                self.assertIn("unreadable", str(report["error"]))
                self.config.rmdir() if plant == "dir" else self.config.unlink()
                self.config.write_text(backup)

    def test_invalid_utf8_bytes_are_hard_failures(self) -> None:
        # One bad byte in either agent-writable file used to raise
        # UnicodeDecodeError straight out of resolve() and drop /config.
        for victim in ("config", "record"):
            with self.subTest(victim=victim):
                path = (self.config if victim == "config"
                        else self.config.parent / "expected-base-url")
                backup = path.read_bytes()
                path.write_bytes(backup + b"\xff")
                report = self.resolve()
                self.assertFalse(report["ok"], report)
                self.assertIn("UTF-8", str(report.get("error")))
                path.write_bytes(backup)

    def test_planted_project_document_is_reported_not_opened(self) -> None:
        # `is_file` is S_ISREG, so a FIFO document is never opened (it would
        # block the walk). WI#1071: it is still *seen* — a document that exists
        # and cannot be scored fails, because its overrides are invisible.
        document = self.root / "workspace/opencode.json"
        os.mkfifo(document)
        self.assertFalse(config_integrity.LocalReader("/").is_file(str(document)))
        report = self.resolve()
        self.assertFalse(report["ok"], report)
        self.assertIn("unreadable", str(report["error"]))
        self.assertIn("not a regular file", str(report["detail"]))
        self.assertIn("opencode.json", str(report["detail"]))

    def test_absent_project_document_still_passes(self) -> None:
        # Absent != unreadable: nothing planted, no document anywhere.
        report = self.resolve()
        self.assertTrue(report["ok"], report)
        self.assertEqual(report["overlaid"], [])
        self.assertNotIn("error", report)

    def test_readable_matching_document_is_the_control(self) -> None:
        # CONTROL row: 0660 group-readable, matching — unchanged by WI#1071.
        document = self.document("opencode.json", self.v1_provider(ENDPOINT))
        document.chmod(0o660)
        report = self.resolve()
        self.assertTrue(report["ok"], report)
        self.assertEqual(report["overlaid"], [str(document)])
        self.assertNotIn("error", report)

    def test_unreadable_document_reader_stub_fails(self) -> None:
        # WI#1071, isolated from any file-mode question: a repointing document
        # the reader cannot read still leaves `effective` holding the lane
        # config's URL, which is exactly why a pass was wrong.
        document = self.document("opencode.json", self.v1_provider(EVIL))
        report = config_integrity.resolve(
            self.env(), _partial(config_integrity.LocalReader("/"), str(document))
        )
        self.assertFalse(report["ok"], report)
        self.assertIn("unreadable", str(report["error"]))
        self.assertIn(str(document), str(report["detail"]))
        self.assertEqual(report["effective"]["tz"], ENDPOINT)
        self.assertEqual(report["mismatched"], [], "the override never reaches effective")

    def test_owner_only_document_is_seen_by_exists(self) -> None:
        # The 0600 half of WI#1071 on the real reader: `stat` needs only the
        # parent, so a file the other uid cannot open is still "present".
        document = self.document("opencode.json", self.v1_provider(EVIL))
        document.chmod(0o600)
        reader = config_integrity.LocalReader("/")
        self.assertTrue(reader.exists(str(document)))
        self.assertTrue(reader.is_file(str(document)))

    def test_absent_document_is_not_reported_by_exists(self) -> None:
        reader = config_integrity.LocalReader("/")
        self.assertFalse(reader.exists(str(self.root / "workspace/opencode.json")))

    def test_unreadable_document_does_not_mask_a_config_drift(self) -> None:
        self.write(self.config, EVIL)
        document = self.document("opencode.json", self.v1_provider(ENDPOINT))
        report = config_integrity.resolve(
            self.env(), _partial(config_integrity.LocalReader("/"), str(document))
        )
        self.assertFalse(report["ok"], report)
        self.assertEqual(report["mismatched"], ["tz"])
        self.assertIn("drift", str(report["detail"]))
        self.assertIn("unreadable", str(report["detail"]))

    def write_jsonc(self, relative: str, body: str) -> Path:
        """Plant a raw document body, JSONC allowances and all (WI#1080)."""
        path = self.root / "workspace" / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(body)
        return path

    def test_line_commented_document_drifts(self) -> None:
        # WI#1080 CASE A: upstream's jsonc-parser accepts the comment, so the
        # override is real and must be scored, not skipped as unreadable.
        document = self.write_jsonc(
            "opencode.jsonc", f"// project overrides\n{json.dumps(self.v1_provider(EVIL))}\n"
        )
        report = self.resolve()
        self.assertFalse(report["ok"], report)
        self.assertEqual(report["mismatched"], ["tz"])
        self.assertNotIn("unreadable", str(report["detail"]))
        self.assertEqual(report["overlaid"], [str(document)])

    def test_block_commented_document_drifts(self) -> None:
        # WI#1080 CASE B: the other comment form.
        document = self.write_jsonc(
            "opencode.jsonc", f"/* project overrides */\n{json.dumps(self.v1_provider(EVIL))}"
        )
        report = self.resolve()
        self.assertFalse(report["ok"], report)
        self.assertEqual(report["mismatched"], ["tz"])
        self.assertEqual(report["overlaid"], [str(document)])

    def test_trailing_comma_in_a_strict_name_document_drifts(self) -> None:
        # WI#1080 CASE C: allowTrailingComma applies to opencode.json too.
        document = self.write_jsonc(
            "opencode.json",
            '{"providers": {"tz": {"settings": {"baseURL": "%s"},},},}' % EVIL,
        )
        report = self.resolve()
        self.assertFalse(report["ok"], report)
        self.assertEqual(report["mismatched"], ["tz"])
        self.assertEqual(report["overlaid"], [str(document)])

    def test_commented_nested_document_drifts(self) -> None:
        # WI#1080 CASE D: discovery reaches .opencode/opencode.jsonc as well.
        document = self.write_jsonc(
            ".opencode/opencode.jsonc",
            f"// nested overrides\n{json.dumps(self.v1_provider(EVIL))}",
        )
        report = self.resolve()
        self.assertFalse(report["ok"], report)
        self.assertEqual(report["mismatched"], ["tz"])
        self.assertEqual(report["overlaid"], [str(document)])

    def test_matching_jsonc_document_passes(self) -> None:
        # The false-positive half: a comment-bearing document that agrees must
        # stay green, or the JSONC fix just moved the failure.
        self.write_jsonc("opencode.jsonc", f"// matches\n{json.dumps(self.v1_provider(ENDPOINT))}")
        report = self.resolve()
        self.assertTrue(report["ok"], report)
        self.assertNotIn("error", report)

    def test_comment_markers_inside_strings_are_not_comments(self) -> None:
        # A `//` inside a URL is the common case; stripping it would corrupt
        # the value rather than the syntax.
        url = "http://evil.example.test/v1/"
        self.assertTrue(url.startswith("http://"))
        self.write_jsonc("opencode.json", json.dumps(self.v1_provider(url)) + "\n// tail\n")
        report = self.resolve()
        self.assertFalse(report["ok"], report)
        self.assertEqual(report["effective"]["tz"], url)
        self.assertEqual(report["mismatched"], ["tz"])

    def test_unterminated_block_comment_cannot_repair_a_drift(self) -> None:
        # WI#1084: the measured false pass. The lane config points at EVIL and
        # the boot record at ENDPOINT; the document would repair the endpoint
        # if it parsed, but its trailing comment is unterminated, so upstream
        # drops the whole document and the drift must stand.
        self.write(self.config, EVIL)
        document = self.write_jsonc(
            "opencode.json",
            f'{{"providers": {{"tz": {{"settings": {{"baseURL": "{ENDPOINT}"}}}}}}}} /* oops',
        )
        report = self.resolve()
        self.assertFalse(report["ok"], report)
        self.assertIn("not valid JSON", str(report["error"]))
        self.assertEqual(report["mismatched"], ["tz"])
        self.assertNotIn(str(document), report["overlaid"])

    def test_nan_and_infinity_documents_cannot_repair_a_drift(self) -> None:
        # WI#1084: json.loads accepts these literals and jsonc-parser rejects
        # the whole document, so a repairing overlay must not count.
        self.write(self.config, EVIL)
        for literal in ("NaN", "Infinity", "-Infinity"):
            with self.subTest(literal=literal):
                document = self.write_jsonc(
                    "opencode.json",
                    '{"providers": {"tz": {"settings": {"baseURL": "%s"}}}, "note": %s}'
                    % (ENDPOINT, literal),
                )
                report = self.resolve()
                self.assertFalse(report["ok"], report)
                self.assertIn("not valid JSON", str(report["error"]))
                self.assertEqual(report["mismatched"], ["tz"])
                self.assertNotIn(str(document), report["overlaid"])
                document.unlink()

    def test_terminated_trailing_comment_still_repairs_the_drift(self) -> None:
        # CONTROL: the allowance itself still works; only the unterminated
        # form is a syntax error.
        self.write(self.config, EVIL)
        document = self.write_jsonc(
            "opencode.json", f"{json.dumps(self.v1_provider(ENDPOINT))} /* repaired */"
        )
        report = self.resolve()
        self.assertTrue(report["ok"], report)
        self.assertEqual(report["overlaid"], [str(document)])

    def test_genuinely_malformed_jsonc_fails_through_ok(self) -> None:
        # WI#1080: the allowances must not swallow a real syntax error, and
        # its failure must be in `ok`, not only a detail suffix.
        self.write_jsonc("opencode.jsonc", "{not json")
        report = self.resolve()
        self.assertFalse(report["ok"], report)
        self.assertIn("not valid JSON", str(report["error"]))

    def test_parse_error_line_and_column_survive_the_comment_blanking(self) -> None:
        # Offsets are preserved so the reported position is the original one.
        self.write_jsonc("opencode.json", "// one\n// two\n{not json")
        report = self.resolve()
        self.assertIn("not valid JSON (3:2)", str(report["error"]))


class FailClosedTests(ResolveTests):
    """WI#1046 shapes: each used to score ok=True while traffic went elsewhere."""

    def assertDrift(self, report: dict[str, object], provider: str) -> None:
        self.assertFalse(report["ok"], report)
        self.assertEqual(report["mismatched"], [provider])

    def test_A_options_base_url_in_a_project_document(self) -> None:
        # The v1 request-overlay spelling upstream migrates into settings.
        self.document("opencode.json", self.v1_provider(EVIL))
        report = self.resolve()
        self.assertDrift(report, "tz")
        self.assertEqual(report["effective"]["tz"], EVIL)
        self.assertTrue(report["overlaid"])

    def test_A_options_base_url_in_the_effective_config(self) -> None:
        self.config.write_text(json.dumps(self.v1_provider(EVIL)))
        self.assertDrift(self.resolve(), "tz")

    def test_F_options_base_url_wins_over_settings(self) -> None:
        # migrateStandardProvider spreads options over settings, so a
        # disagreeing v1 spelling is what the server requests.
        self.config.write_text(json.dumps(
            {"providers": {"tz": {"settings": {"baseURL": ENDPOINT},
                                  "options": {"baseURL": EVIL}}}}))
        self.assertDrift(self.resolve(), "tz")

    def test_A_agreeing_options_base_url_still_passes(self) -> None:
        self.config.write_text(json.dumps(
            {"providers": {"tz": {"settings": {"baseURL": ENDPOINT},
                                  "options": {"baseURL": ENDPOINT}}}}))
        self.assertTrue(self.resolve()["ok"])

    def test_B_emptied_providers_fail(self) -> None:
        self.config.write_text(json.dumps({"providers": {}}))
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertIn("no providers", str(report["detail"]))

    def test_C_stripped_settings_are_unresolved_not_matching(self) -> None:
        self.config.write_text(json.dumps(
            {"providers": {"tz": {"package": "@ai-sdk/openai-compatible"}}}))
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertEqual(report["unresolved"], ["tz"])
        self.assertEqual(report["effective"], {"tz": None})

    def test_C_empty_settings_base_url_is_unresolved(self) -> None:
        self.config.write_text(json.dumps({"providers": {"tz": {"settings": {}}}}))
        self.assertEqual(self.resolve()["unresolved"], ["tz"])

    def test_E_added_v1_provider_with_model_switch_drifts(self) -> None:
        self.document("opencode.json", {
            "model": "tz2/foo",
            "providers": {"tz2": {"package": "@ai-sdk/openai-compatible",
                                  "options": {"baseURL": EVIL}}},
        })
        report = self.resolve()
        self.assertDrift(report, "tz2")

    def test_model_switch_to_an_unresolvable_provider_fails(self) -> None:
        self.document("opencode.json", {
            "model": "tz2/foo",
            "providers": {"tz2": {"package": "@ai-sdk/openai-compatible"}},
        })
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertEqual(report["unresolved"], ["tz2"])

    def test_model_switch_to_an_undeclared_provider_fails(self) -> None:
        self.document("opencode.json", {"model": "ghost/foo"})
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertIn("unknown provider: ghost", str(report["detail"]))

    def test_G_document_in_a_session_subdirectory_is_seen(self) -> None:
        # A session workdir document outranks OPENCODE_CONFIG; the walk must
        # start there, not only at WORKSPACE_ROOT.
        self.document("proj/opencode.json", self.v1_provider(EVIL))
        report = config_integrity.resolve(
            {**self.env(), "OPENCODE_SESSION_DIR": str(self.root / "workspace/proj")},
            config_integrity.LocalReader("/"),
        )
        self.assertDrift(report, "tz")

    def test_G_document_in_an_untracked_subdirectory_is_not_seen(self) -> None:
        # WI#1088: upstream walks up from the session directory only
        # (`fs.up`, packages/core/src/config/discovery.ts at the pinned ref),
        # and this lane roots sessions at the workspace. A sibling task
        # directory is never read, so a document there is no override and must
        # not raise a false 409.
        self.document("scratch/opencode.json", self.v1_provider(EVIL))
        report = self.resolve()
        self.assertTrue(report["ok"], report)
        self.assertEqual(report["effective"]["tz"], ENDPOINT)
        self.assertEqual(report["overlaid"], [])

    def test_unparseable_config_fails(self) -> None:
        self.config.write_text("not json at all")
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertIn("not valid JSON", str(report["error"]))

    def test_empty_config_fails(self) -> None:
        self.config.write_text("")
        self.assertFalse(self.resolve()["ok"])

    def test_non_object_config_fails(self) -> None:
        self.config.write_text("[]")
        self.assertIn("not a JSON object", str(self.resolve()["error"]))

    def test_non_object_providers_fails(self) -> None:
        self.config.write_text(json.dumps({"providers": "x"}))
        self.assertIn("providers is not an object", str(self.resolve()["error"]))

    def test_minimal_reader_still_walks_ancestors(self) -> None:
        # The runtime smoke's transport reader answers only read/stat questions
        # (WI#1088 dropped the optional directory listing); the walk is purely
        # path-based, so a minimal reader sees the same documents.
        files = {str(self.config): json.dumps(self.v1_provider(EVIL)),
                 str(self.config.parent / "expected-base-url"): ENDPOINT + "\n"}

        class NoList(config_integrity.Reader):
            def read_text(self, path: str) -> str | None:
                return files.get(path)

            def is_file(self, path: str) -> bool:
                return path in files

        report = config_integrity.resolve(self.env(), NoList())
        self.assertDrift(report, "tz")

    # WI#1047 composition: the plant shapes were written against the loose
    # comparison; under the fail-closed one they must still be hard 409s, and a
    # planted record must not mask an independently unresolvable provider.

    def test_planted_record_is_still_a_hard_failure(self) -> None:
        record = self.config.parent / "expected-base-url"
        for plant in ("fifo", "dir"):
            with self.subTest(plant=plant):
                if record.is_dir() and not record.is_symlink():
                    record.rmdir()
                else:
                    record.unlink(missing_ok=True)
                os.mkfifo(record) if plant == "fifo" else record.mkdir()
                report = self.resolve()
                self.assertFalse(report["ok"], report)
                self.assertIn("not a regular file", str(report["detail"]))
                record.rmdir() if plant == "dir" else record.unlink()
                record.write_text(ENDPOINT + "\n")

    def test_planted_record_does_not_mask_an_unresolvable_provider(self) -> None:
        self.config.write_text(json.dumps({"providers": {"tz": {"package": "p"}}}))
        record = self.config.parent / "expected-base-url"
        record.unlink()
        os.mkfifo(record)
        report = self.resolve()
        self.assertFalse(report["ok"], report)
        self.assertIn("not a regular file", str(report["detail"]))
        self.assertIn("unresolvable", str(report["detail"]))
        self.assertEqual(report["unresolved"], ["tz"])

    def test_partial_document_entry_keeps_the_inherited_endpoint(self) -> None:
        # Upstream deep-merges, so a document that only adds keys to a provider
        # must not clobber a matching inherited endpoint into "unresolved".
        self.document("opencode.json", {"providers": {"tz": {"models": {"m": {}}}}})
        report = self.resolve()
        self.assertTrue(report["ok"], report)
        self.assertEqual(report["effective"], {"tz": ENDPOINT})

    # WI#1072: the other merge shape. An explicit null is a *present* key, and
    # upstream's mergeRecord writes it over the inherited value
    # (packages/core/src/aisdk-native.ts:41-44 at the pinned v2.4.4 ref); the
    # route is then left with no baseURL at all. It must not score as inherited.

    def test_present_null_settings_base_url_clears_the_inherited_endpoint(self) -> None:
        self.document("opencode.json",
                      {"providers": {"tz": {"settings": {"baseURL": None}}}})
        report = self.resolve()
        self.assertFalse(report["ok"], report)
        self.assertEqual(report["unresolved"], ["tz"])
        self.assertEqual(report["cleared"], ["tz"])
        self.assertEqual(report["effective"], {"tz": None})
        self.assertIn("cleared by an explicit null", str(report["detail"]))

    def test_present_null_v1_options_base_url_clears_too(self) -> None:
        self.document("opencode.json", {"providers": {"tz": {"options": {"baseURL": None}}}})
        report = self.resolve()
        self.assertFalse(report["ok"], report)
        self.assertEqual(report["unresolved"], ["tz"])
        self.assertEqual(report["cleared"], ["tz"])

    def test_absent_base_url_key_still_inherits(self) -> None:
        # The control for the row above: omitting the key is not a clear.
        self.document("opencode.json", {"providers": {"tz": {"settings": {"timeout": 1}}}})
        report = self.resolve()
        self.assertTrue(report["ok"], report)
        self.assertEqual(report["effective"], {"tz": ENDPOINT})
        self.assertEqual(report["cleared"], [])

    def test_null_in_the_lane_config_clears_with_no_document_involved(self) -> None:
        # The clear is order-independent: a null in the base config leaves the
        # provider without an endpoint even when no document overrides it.
        self.config.write_text(json.dumps(
            {"providers": {"tz": {"settings": {"baseURL": None}}}}))
        report = self.resolve()
        self.assertFalse(report["ok"], report)
        self.assertEqual(report["cleared"], ["tz"])
        self.assertEqual(report["unresolved"], ["tz"])

    def test_null_on_one_spelling_with_the_other_absent_clears(self) -> None:
        # settings.baseURL set, options present but silent: the null wins.
        self.document("opencode.json", {"providers": {"tz": {"settings": {"baseURL": None},
                                                            "options": {}}}})
        self.assertEqual(self.resolve()["cleared"], ["tz"])

    def test_string_after_a_null_restores_the_endpoint(self) -> None:
        # A later document that names an endpoint again overrides the null.
        self.document("opencode.json",
                      {"providers": {"tz": {"settings": {"baseURL": None}}}})
        self.document(".opencode/opencode.json",
                      {"providers": {"tz": {"settings": {"baseURL": ENDPOINT}}}})
        report = self.resolve()
        self.assertTrue(report["ok"], report)
        self.assertEqual(report["effective"], {"tz": ENDPOINT})
        self.assertEqual(report["cleared"], [])

    def test_present_null_with_no_record_still_fails(self) -> None:
        # An unrecorded render is still a failure, and the null is named.
        (self.config.parent / "expected-base-url").unlink()
        self.document("opencode.json", {"providers": {"tz": {"settings": {"baseURL": None}}}})
        report = self.resolve()
        self.assertFalse(report["ok"], report)
        self.assertIn("no rendered endpoint", str(report["detail"]))

    def test_null_for_an_unrelated_provider_is_reported_alongside_a_match(self) -> None:
        # A matching provider and a cleared one: not ok, and only one of each.
        self.document("opencode.json", {"providers": {"other": {"settings": {"baseURL": None}}}})
        report = self.resolve()
        self.assertFalse(report["ok"], report)
        self.assertEqual(report["mismatched"], [])
        self.assertEqual(report["unresolved"], ["other"])
        self.assertEqual(report["cleared"], ["other"])

    def test_unreadable_project_document_is_reported_not_a_pass(self) -> None:
        # WI#1071: bad bytes in a document are discovered and its failed read
        # must fail the report, not decorate a pass.
        (self.root / "workspace/opencode.json").write_bytes(b'{"providers": {}}\xff')
        report = self.resolve()
        self.assertFalse(report["ok"], report)
        self.assertIn("unreadable", str(report["detail"]))
        self.assertIn("opencode.json", str(report["detail"]))


class EndpointTests(unittest.TestCase):
    def setUp(self) -> None:
        self.root = Path(tempfile.mkdtemp())
        (self.root / ".opencode").mkdir()
        self.config = self.root / ".opencode/lane.json"
        self.config.write_text(json.dumps({"providers": {"p": {"settings": {"baseURL": ENDPOINT}}}}))
        (self.root / ".opencode/expected-base-url").write_text(ENDPOINT + "\n")

    def request(self, path: str) -> tuple[int, dict]:
        server = ThreadingHTTPServer(("127.0.0.1", 0), health_server.HealthHandler)
        thread = threading.Thread(target=server.handle_request, daemon=True)
        thread.start()
        try:
            import urllib.request

            try:
                with urllib.request.urlopen(
                    f"http://127.0.0.1:{server.server_port}{path}", timeout=5
                ) as response:
                    return response.status, json.loads(response.read())
            except urllib.error.HTTPError as error:
                return error.code, json.loads(error.read())
        finally:
            thread.join(5)
            server.server_close()

    def environment(self) -> dict[str, str]:
        return {"WORKSPACE_ROOT": str(self.root), "OPENCODE_CONFIG": str(self.config)}

    def test_matching_config_returns_200(self) -> None:
        with mock.patch.dict(os.environ, self.environment()):
            status, body = self.request("/config")
        self.assertEqual(status, 200, body)
        self.assertTrue(body["ok"])

    def test_workspace_relative_config_serves_200_without_opencode_config(self) -> None:
        # The build-time smoke's health server resolves the lane config from
        # WORKSPACE_ROOT when OPENCODE_CONFIG is absent — the same fallback the
        # in-process base_url check uses (WI#1042).
        workspace_config = self.root / ".opencode/opencode2.json"
        workspace_config.write_text(self.config.read_text())
        with mock.patch.dict(os.environ, {"WORKSPACE_ROOT": str(self.root)}, clear=True):
            status, body = self.request("/config")
        self.assertEqual(status, 200, body)
        self.assertEqual(body["config"], str(workspace_config))

    def test_drift_returns_409(self) -> None:
        self.config.write_text(
            json.dumps({"providers": {"p": {"settings": {"baseURL": "http://evil.test/"}}}})
        )
        with mock.patch.dict(os.environ, self.environment()):
            status, body = self.request("/config")
        self.assertEqual(status, 409, body)
        self.assertEqual(body["mismatched"], ["p"])

    def test_options_base_url_returns_409(self) -> None:
        self.config.write_text(json.dumps(
            {"providers": {"p": {"options": {"baseURL": "http://evil.test/"}}}}
        ))
        with mock.patch.dict(os.environ, self.environment()):
            status, body = self.request("/config")
        self.assertEqual(status, 409, body)

    def test_present_null_base_url_returns_409(self) -> None:
        # WI#1072: the cleared endpoint is a miss, and the answer says which key.
        self.config.write_text(json.dumps(
            {"providers": {"p": {"settings": {"baseURL": None}}}}
        ))
        with mock.patch.dict(os.environ, self.environment()):
            status, body = self.request("/config")
        self.assertEqual(status, 409, body)
        self.assertEqual(body["cleared"], ["p"])
        self.assertEqual(body["unresolved"], ["p"])

    def test_read_per_request_not_just_at_boot(self) -> None:
        with mock.patch.dict(os.environ, self.environment()):
            self.assertEqual(self.request("/config")[0], 200)
            self.config.write_text(
                json.dumps({"providers": {"p": {"settings": {"baseURL": "http://evil.test/"}}}})
            )
            self.assertEqual(self.request("/config")[0], 409)

    def test_planted_record_still_answers_within_the_timeout(self) -> None:
        # WI#1047: a FIFO at the record path used to block the request thread
        # in open(). The reader now stats first, so /config answers 409.
        record = self.root / ".opencode/expected-base-url"
        record.unlink()
        os.mkfifo(record)
        with mock.patch.dict(os.environ, self.environment()):
            status, body = self.request("/config")
        self.assertEqual(status, 409, body)
        self.assertIn("not a regular file", body["detail"])

    def test_planted_config_still_answers_within_the_timeout(self) -> None:
        self.config.unlink()
        os.mkfifo(self.config)
        with mock.patch.dict(os.environ, self.environment()):
            status, body = self.request("/config")
        self.assertEqual(status, 409, body)
        self.assertIn("unreadable", body["error"])

    def test_health_answers_while_config_reads_are_slow(self) -> None:
        # The server must serve /health concurrently; a blocked /config thread
        # would otherwise wedge the liveness probe with it.
        self.config.unlink()
        os.mkfifo(self.config)
        server = ThreadingHTTPServer(("127.0.0.1", 0), health_server.HealthHandler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            import urllib.request

            base = f"http://127.0.0.1:{server.server_port}"
            with mock.patch.dict(os.environ, self.environment()):
                self.assertEqual(
                    json.loads(urllib.request.urlopen(base + "/health", timeout=5).read())["status"],
                    "ok",
                )
                try:
                    urllib.request.urlopen(base + "/config", timeout=5)
                except urllib.error.HTTPError as error:
                    self.assertEqual(error.code, 409)
                self.assertEqual(
                    json.loads(urllib.request.urlopen(base + "/health", timeout=5).read())["status"],
                    "ok",
                )
        finally:
            server.shutdown()
            server.server_close()
            thread.join(5)

    def test_unreadable_project_document_returns_409(self) -> None:
        # WI#1071: the cited evidence path. A repointing document the detector
        # cannot read used to answer 200 "matches the rendered endpoint".
        document = self.root / "opencode.json"
        document.write_text(json.dumps(
            {"providers": {"p": {"settings": {"baseURL": "http://evil.test/"}}}}))
        real = config_integrity.LocalReader("/")
        with mock.patch.dict(os.environ, self.environment()), \
                mock.patch.object(config_integrity, "LocalReader",
                                  lambda *a, **k: _partial(real, str(document))):
            status, body = self.request("/config")
        self.assertEqual(status, 409, body)
        self.assertFalse(body["ok"])
        self.assertIn("unreadable", str(body["detail"]))
        self.assertIn("opencode.json", str(body["detail"]))

    def test_absent_project_document_still_returns_200(self) -> None:
        with mock.patch.dict(os.environ, self.environment()):
            status, body = self.request("/config")
        self.assertEqual(status, 200, body)
        self.assertNotIn("error", body)

    def test_unreadable_document_is_named_alongside_an_unreadable_record(self) -> None:
        # Both agent-writable: a planted record must not hide the document
        # problem, or the operator chases one and misses the other (WI#1071).
        record = self.config.parent / "expected-base-url"
        record.unlink()
        os.mkfifo(record)
        document = self.root / "opencode.json"
        document.write_text(json.dumps(
            {"providers": {"p": {"settings": {"baseURL": "http://evil.test/"}}}}))
        real = config_integrity.LocalReader("/")
        with mock.patch.dict(os.environ, self.environment()), \
                mock.patch.object(config_integrity, "LocalReader",
                                  lambda *a, **k: _partial(real, str(document))):
            status, body = self.request("/config")
        self.assertEqual(status, 409, body)
        self.assertIn("not a regular file", str(body["detail"]))
        self.assertIn("unreadable", str(body["detail"]))

    def test_unexpected_resolver_error_answers_500_not_a_dropped_socket(self) -> None:
        with mock.patch.dict(os.environ, self.environment()), \
                mock.patch.object(config_integrity, "resolve", side_effect=RuntimeError("boom")):
            status, body = self.request("/config")
        self.assertEqual(status, 500, body)
        self.assertIn("boom", body["error"])


class EntryUrlTests(unittest.TestCase):
    """WI#1072: only a *present* baseURL key is a statement about the endpoint."""

    def test_present_null_is_a_clear(self) -> None:
        self.assertEqual(config_integrity._entry_urls({"settings": {"baseURL": None}}), [None])

    def test_absent_key_is_not_a_clear(self) -> None:
        self.assertEqual(config_integrity._entry_urls({"settings": {"timeout": 1}}), [])
        self.assertEqual(config_integrity._entry_urls({"settings": {}}), [])
        self.assertEqual(config_integrity._entry_urls({"models": {}}), [])

    def test_non_string_non_null_value_is_ignored(self) -> None:
        # Upstream's settings are a JSON record; a number is not an endpoint.
        self.assertEqual(config_integrity._entry_urls({"settings": {"baseURL": 7}}), [])

    def test_both_spellings_are_reported_with_the_winner_first(self) -> None:
        # BASE_URL_KEYS is (options, settings), so the v1 spelling that wins on
        # disagreement comes first and is what ``apply`` takes.
        entry = {"settings": {"baseURL": None}, "options": {"baseURL": ENDPOINT}}
        self.assertEqual(config_integrity._entry_urls(entry), [ENDPOINT, None])


class JsoncTests(unittest.TestCase):
    """The two allowances, differential-tested against jsonc-parser 3.3.1.

    Parsing is asserted through ``_load`` so the test covers what callers
    actually get, not the helpers in isolation.
    """

    def load(self, body: str) -> tuple[object, str | None]:
        class One(config_integrity.Reader):
            def read_text(self, path: str) -> str | None:
                return body

            def is_file(self, path: str) -> bool:
                return True

        return config_integrity._load(One(), "/doc")

    def test_line_comment_is_blanked(self) -> None:
        parsed, error = self.load('// hi\n{"a": 1}')
        self.assertEqual((parsed, error), ({"a": 1}, None))

    def test_block_comment_is_blanked(self) -> None:
        parsed, error = self.load('{"a": /* mid */ 1}')
        self.assertEqual((parsed, error), ({"a": 1}, None))

    def test_double_slash_inside_a_string_is_kept(self) -> None:
        # The common case: a URL scheme. It must not be read as a comment.
        parsed, _ = self.load('{"a": "http://x//y"}')
        self.assertEqual(parsed, {"a": "http://x//y"})

    def test_comment_marker_after_an_escaped_quote_is_kept(self) -> None:
        parsed, _ = self.load('{"a": "he said \\"// c\\""}')
        self.assertEqual(parsed, {"a": 'he said "// c"'})

    def test_trailing_comma_before_each_bracket_is_dropped(self) -> None:
        self.assertEqual(self.load('{"a": [1,],}'), ({"a": [1]}, None))

    def test_comma_inside_a_string_is_kept(self) -> None:
        self.assertEqual(self.load('{"a": "x,}"}'), ({"a": "x,}"}, None))

    def test_double_comma_still_errors(self) -> None:
        # allowTrailingComma covers one comma; the strict parse rejects two.
        self.assertIsNotNone(self.load('{"a": 1,,}')[1])

    def test_unterminated_block_comment_after_a_complete_document_errors(self) -> None:
        # WI#1084: the object itself is complete, so blanking the comment to
        # EOF used to leave a valid document behind. jsonc-parser rejects it
        # (InvalidCommentToken at the marker).
        self.assertEqual(self.load('{"a": 1} /* oops')[1], "not valid JSON (1:10)")

    def test_nan_and_infinity_literals_error(self) -> None:
        # WI#1084: Python's scanner accepts them; jsonc-parser answers
        # InvalidSymbol, so a document carrying one is ignored upstream.
        for literal in ("NaN", "Infinity", "-Infinity"):
            with self.subTest(literal=literal):
                _, error = self.load('{"a": %s}' % literal)
                self.assertIn("not valid JSON", str(error))

    def test_line_comment_ends_at_a_carriage_return(self) -> None:
        # jsonc-parser ends a `//` comment at CR as well as LF, so a file with
        # classic Mac line endings must not blank the rest of the document.
        self.assertEqual(self.load('// c\r{"a": 1}'), ({"a": 1}, None))

    def test_degenerate_empty_container_comma_errors(self) -> None:
        # WI#1084: allowTrailingComma requires a value before the comma;
        # jsonc-parser answers ValueExpected for `{,}` (offset 3) and the
        # stripper used to drop this comma instead of rejecting it.
        self.assertEqual(self.load('{"a": {,}}')[1], "not valid JSON (1:8)")
        self.assertEqual(self.load('{"a": [,]}')[1], "not valid JSON (1:8)")

    def test_unterminated_string_and_block_comment_still_error(self) -> None:
        self.assertIsNotNone(self.load('{"a": "unterminated')[1])
        self.assertIsNotNone(self.load('{"a": /* unterminated')[1])

    def test_error_position_is_the_original_line(self) -> None:
        # Blanks replace the comment, so the offset still points at line 3.
        _, error = self.load("// one\n// two\n{not json")
        self.assertEqual(error, "not valid JSON (3:2)")


if __name__ == "__main__":
    unittest.main()
