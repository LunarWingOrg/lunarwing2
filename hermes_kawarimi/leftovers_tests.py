"""Unit tests for the "What stays behind" inventory and its renderer.

No root, no DB: every case builds a synthetic home in a temporary directory.
The security cases matter as much as the counting ones — the report is the
only place an operator learns what was dropped, so it must be complete and it
must never carry a prompt, a destination, a header, a credential or a media
file name out of the source home.
"""

from __future__ import annotations

import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from hermes_kawarimi import cli, leftovers, wizard
from hermes_kawarimi.extract import extract
from hermes_kawarimi.leftovers_scan import LeftoverInventory, read_leftovers
from hermes_kawarimi.mapper import map_agent

# Values that must never appear in a report line.
SECRETS = (
    "SECRET PROMPT",
    "LONG PROMPT",
    "private job name",
    "private-id-",
    "Bearer LEAK",
    "https://mcp.example",
    "chat-123",
    "secret-file-name",
    "photo-of-user",
    "rm -rf",
)


def _home(tmp: str) -> Path:
    home = Path(tmp)
    (home / "SOUL.md").write_text("persona", encoding="utf-8")
    return home


def _six_jobs(home: Path, *, encoding: str = "utf-8") -> None:
    (home / "cron").mkdir()
    jobs = []
    for index in range(6):
        prompt = "  SECRET PROMPT  " if index == 0 else "LONG PROMPT " * 8
        # Hermes derives the default name from the first 50 characters of
        # the trimmed prompt. Several distinct jobs can have the same name.
        name = "private job name" if index == 5 else prompt.strip()[:50].strip()
        jobs.append(
            {
                "id": f"private-id-{index}",
                "name": name,
                "prompt": prompt,
                "delivery": {"chat": "chat-123"},
                "headers": {"Authorization": "Bearer LEAK"},
            }
        )
    (home / "cron" / "jobs.json").write_text(
        json.dumps({"jobs": jobs}), encoding=encoding
    )


def _report(inventory: LeftoverInventory) -> str:
    return "\n".join(leftovers.leftover_lines(inventory))


class ScheduleCountTest(unittest.TestCase):
    def test_six_jobs_are_all_accounted_for(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = _home(tmp)
            _six_jobs(home)
            inventory = read_leftovers(home)
        self.assertEqual(inventory.schedules.items, 6)
        self.assertEqual(inventory.schedules.unreadable, 0)
        self.assertEqual(inventory.schedules.entries, [f"job {n}" for n in range(1, 7)])
        self.assertIn(
            "6 cron schedules found · 0 activated · 6 need review",
            _report(inventory),
        )

    def test_a_mapping_of_jobs_is_accepted(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = _home(tmp)
            (home / "cron").mkdir()
            (home / "cron" / "jobs.json").write_text(
                json.dumps({"a": {"name": "one"}, "b": {"name": "two"}}),
                encoding="utf-8",
            )
            inventory = read_leftovers(home)
        self.assertEqual(inventory.schedules.items, 2)
        self.assertEqual(inventory.schedules.entries, ["job 1", "job 2"])

    def test_job_keys_and_fallback_fields_never_reach_labels_or_warnings(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = _home(tmp)
            (home / "cron").mkdir()
            jobs = {
                "private-key": {},
                "private-invalid-key": None,
                "a": {"slug": "private-slug"},
                "b": {"title": "private-title"},
            }
            (home / "cron" / "jobs.json").write_text(
                json.dumps({"jobs": jobs}), encoding="utf-8"
            )
            inventory = read_leftovers(home)
        self.assertEqual(inventory.schedules.entries, ["job 1", "job 3", "job 4"])
        self.assertEqual(inventory.schedules.unreadable, 1)
        self.assertIn("entry 2 is not an object", _report(inventory))
        self.assertNotIn("private", _report(inventory))

    def test_wrapped_jobs_with_a_utf8_bom_are_counted(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = _home(tmp)
            _six_jobs(home, encoding="utf-8-sig")
            inventory = read_leftovers(home)
        self.assertEqual(inventory.schedules.items, 6)
        self.assertEqual(inventory.schedules.unreadable, 0)
        self.assertEqual(inventory.warnings, [])

    def test_listing_limit_preserves_the_full_count(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = _home(tmp)
            (home / "cron").mkdir()
            (home / "cron" / "jobs.json").write_text(json.dumps([{}] * 28))
            inventory = read_leftovers(home)
        expected = [f"job {n}" for n in range(1, 26)]
        self.assertEqual(inventory.schedules.entries, expected)
        report = _report(inventory)
        self.assertIn("28 cron schedules found · 0 activated · 28 need review", report)
        self.assertIn("… and 3 more", report)

    def test_an_unreadable_store_is_not_an_empty_one(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = _home(tmp)
            (home / "cron").mkdir()
            (home / "cron" / "jobs.json").write_text("{not json", encoding="utf-8")
            inventory = read_leftovers(home)
        self.assertEqual(inventory.schedules.items, 0)
        self.assertEqual(inventory.schedules.unreadable, 1)
        self.assertIn("could not be read", _report(inventory))
        self.assertNotIn("0 cron schedules", _report(inventory))

    def test_an_absent_store_reports_nothing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            inventory = read_leftovers(_home(tmp))
        self.assertEqual(inventory.present, ())
        self.assertEqual(inventory.warnings, [])
        self.assertIn("nothing found in the categories scanned", _report(inventory))


class McpServerTest(unittest.TestCase):
    def test_servers_are_counted_by_name_only(self) -> None:
        config = {
            "mcp_servers": {
                "study-notes": {
                    "url": "https://mcp.example",
                    "headers": {"Authorization": "Bearer LEAK"},
                }
            }
        }
        with tempfile.TemporaryDirectory() as tmp:
            inventory = read_leftovers(_home(tmp), config)
        self.assertEqual(inventory.mcp_servers.items, 1)
        self.assertEqual(inventory.mcp_servers.entries, ["study-notes"])
        report = _report(inventory)
        self.assertIn("1 MCP servers found · 0 registered · 1 need manual setup", report)
        for secret in ("https://mcp.example", "Bearer LEAK"):
            self.assertNotIn(secret, report)

    def test_a_non_mapping_block_is_a_counted_gap(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            inventory = read_leftovers(_home(tmp), {"mcp_servers": "nope"})
        self.assertEqual(inventory.mcp_servers.unreadable, 1)


class MediaTest(unittest.TestCase):
    def test_media_is_counted_but_never_named(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = _home(tmp)
            (home / "pastes").mkdir()
            (home / "pastes" / "secret-file-name.txt").write_text("x", encoding="utf-8")
            (home / "image_cache").mkdir()
            (home / "image_cache" / "photo-of-user.png").write_bytes(b"\x89PNG")
            inventory = read_leftovers(home)
        self.assertEqual(inventory.media.items, 2)
        report = _report(inventory)
        self.assertIn("2 attachment media files found · 0 references relinked", report)
        self.assertNotIn("2 need re-linking", report)
        self.assertIn("file names are not shown", report)
        for secret in ("secret-file-name", "photo-of-user"):
            self.assertNotIn(secret, report)

    def test_a_nested_media_file_is_counted(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = _home(tmp)
            nested = home / "audio_cache" / "2026" / "12"
            nested.mkdir(parents=True)
            (nested / "clip.ogg").write_bytes(b"ogg")
            inventory = read_leftovers(home)
        self.assertEqual(inventory.media.items, 1)


class BehaviourTest(unittest.TestCase):
    def test_hooks_and_plugin_data_are_inventoried_without_running(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = _home(tmp)
            (home / "hooks").mkdir()
            (home / "hooks" / "pre-tool.sh").write_text("#!/bin/sh\nrm -rf /", encoding="utf-8")
            (home / "plugin-data").mkdir()
            (home / "plugin-data" / "notes.db").write_text("x", encoding="utf-8")
            inventory = read_leftovers(home)
        self.assertEqual(inventory.hooks.items, 1)
        self.assertEqual(inventory.plugin_data.items, 1)
        report = _report(inventory)
        self.assertIn("1 hooks found · 0 executed · 1 need review", report)
        self.assertIn("pre-tool.sh", report)
        self.assertNotIn("rm -rf", report)


class LeakTest(unittest.TestCase):
    def test_no_source_content_reaches_the_report(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = _home(tmp)
            _six_jobs(home)
            (home / "config.yaml").write_text(
                "mcp_servers:\n  study-notes:\n    url: https://mcp.example\n"
                "    headers:\n      Authorization: Bearer LEAK\n",
                encoding="utf-8",
            )
            (home / "pastes").mkdir()
            (home / "pastes" / "secret-file-name.txt").write_text("x", encoding="utf-8")
            (home / "image_cache").mkdir()
            (home / "image_cache" / "photo-of-user.png").write_bytes(b"\x89PNG")
            (home / "hooks").mkdir()
            (home / "hooks" / "pre-tool.sh").write_text("#!/bin/sh\nrm -rf /", encoding="utf-8")
            mapped = map_agent(extract(str(home)))
        report = _report(mapped.leftovers)
        for secret in SECRETS:
            self.assertNotIn(secret, report)

    def test_a_markup_name_cannot_inject_console_styling(self) -> None:
        config = {"mcp_servers": {"[bold red]pwned[/bold red]": {}}}
        with tempfile.TemporaryDirectory() as tmp:
            report = _report(read_leftovers(_home(tmp), config))
        self.assertIn(r"\[bold red\]pwned\[/bold red\]", report)
        self.assertNotIn("- [bold red]pwned", report)


class WizardDecisionTest(unittest.TestCase):
    def test_leftovers_become_decisions(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = _home(tmp)
            _six_jobs(home)
            mapped = map_agent(extract(str(home)))
        result = wizard.review(mapped)
        self.assertTrue(result.ok)
        self.assertTrue(
            any("6 cron schedules found · 0 activated · 6 need review" in d
                for d in result.decisions)
        )

    def test_a_home_without_leftovers_adds_no_decision(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            mapped = map_agent(extract(str(_home(tmp))))
        self.assertEqual(wizard.review(mapped).decisions, [])

    def test_the_inventory_survives_the_map(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = _home(tmp)
            _six_jobs(home)
            snap = extract(str(home))
        self.assertIsNotNone(snap.leftovers)
        self.assertEqual(map_agent(snap).leftovers, snap.leftovers)


class CliPreviewTest(unittest.TestCase):
    """inspect and the dry run must show the same summary as the wizard."""

    def _run(self, command: str, home: Path, *extra: str) -> str:
        argv = [command, "--source", str(home)]
        if command != "inspect":
            argv.extend(["--tenant", "kageho", *extra])
        lines: list[str] = []
        with (
            mock.patch.object(cli, "out", side_effect=lines.append),
            mock.patch.object(wizard, "_known_tenants", return_value=[]),
            mock.patch.object(wizard, "_interactive", return_value=False),
            mock.patch("builtins.input", return_value=""),
            mock.patch("builtins.print"),
        ):
            code = cli.main(argv)
        self.assertEqual(code, 0)
        return "\n".join(lines)

    def test_every_preview_numbers_jobs_and_omits_prompt_derived_names(self) -> None:
        home = _home(self.enterContext(tempfile.TemporaryDirectory()))
        _six_jobs(home)
        for command in ("inspect", "import", "wizard"):
            with self.subTest(command=command):
                report = self._run(command, home)
                self.assertIn("What stays behind", report)
                self.assertIn(
                    "6 cron schedules found · 0 activated · 6 need review", report
                )
                for secret in SECRETS:
                    self.assertNotIn(secret, report)
                labels = [
                    line.strip() for line in report.splitlines() if "- job " in line
                ]
                self.assertEqual(labels, [f"- job {n}" for n in range(1, 7)])
                if command != "inspect":
                    self.assertIn("DRY RUN", report)

    def test_every_preview_flags_an_inaccessible_cron_directory(self) -> None:
        home = _home(self.enterContext(tempfile.TemporaryDirectory()))
        _six_jobs(home)
        jobs = home / "cron" / "jobs.json"
        real_stat = Path.stat

        # A privileged CI runner can still traverse a mode-000 directory.
        def deny_jobs_lookup(path: Path, **kwargs: bool) -> os.stat_result:
            if path == jobs:
                raise PermissionError("cannot traverse cron/")
            return real_stat(path, **kwargs)

        with mock.patch.object(Path, "stat", deny_jobs_lookup):
            for command in ("inspect", "import", "wizard"):
                with self.subTest(command=command):
                    report = self._run(command, home)
                    self.assertIn("cron schedules: count unknown", report)
                    self.assertIn("cron/jobs.json could not be read", report)
                    self.assertNotIn("nothing found in the categories scanned", report)

    def test_unparsed_config_leaves_mcp_count_unknown_in_every_preview(self) -> None:
        home = _home(self.enterContext(tempfile.TemporaryDirectory()))
        config = home / "config.yaml"
        for command in ("inspect", "import", "wizard"):
            with self.subTest(command=command, reason="invalid YAML"):
                config.write_text("mcp_servers: [private-value\n")
                report = self._run(command, home)
                self.assertIn("MCP servers: count unknown", report)
                self.assertNotIn("private-value", report)
                self.assertNotIn("every source store", report)
            with self.subTest(command=command, reason="missing PyYAML"):
                config.write_text("mcp_servers:\n  study-notes: {}\n")
                with mock.patch.dict("sys.modules", {"yaml": None}):
                    report = self._run(command, home)
                self.assertIn("pyyaml not installed", report)
                self.assertIn("MCP servers: count unknown", report)
                self.assertNotIn("every source store", report)

    def test_copy_dir_plans_a_file_without_relinking_messages(self) -> None:
        home = _home(self.enterContext(tempfile.TemporaryDirectory()))
        (home / "pastes").mkdir()
        (home / "pastes" / "secret-file-name.txt").write_text("fixture")
        for command in ("import", "wizard"):
            with self.subTest(command=command):
                report = self._run(command, home, "--copy-dir", "pastes")
                self.assertIn(f"{home}/pastes (1 file", report)
                self.assertIn(
                    "1 attachment media files found · 0 references relinked", report
                )
                self.assertNotIn("0 copied", report)
                self.assertNotIn("secret-file-name", report)

    def test_the_counts_are_not_buried_in_the_warning_list(self) -> None:
        home = _home(self.enterContext(tempfile.TemporaryDirectory()))
        _six_jobs(home)
        snapshot = extract(str(home))
        snapshot.warnings.extend(f"warning {n}" for n in range(22))
        with mock.patch.object(cli, "extract", return_value=snapshot):
            report = self._run("inspect", home)
        self.assertIn("Warnings (22)", report)
        self.assertIn("… and 2 more", report)
        self.assertIn("6 cron schedules found · 0 activated · 6 need review", report)


if __name__ == "__main__":
    unittest.main()
