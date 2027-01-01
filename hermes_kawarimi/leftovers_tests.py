"""Unit tests for the "What stays behind" inventory and its renderer.

No root, no DB: every case builds a synthetic home in a temporary directory.
The security cases matter as much as the counting ones — the report is the
only place an operator learns what was dropped, so it must be complete and it
must never carry a prompt, a destination, a header, a credential or a media
file name out of the source home.
"""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from hermes_kawarimi import leftovers
from hermes_kawarimi.extract import extract
from hermes_kawarimi.leftovers_scan import LeftoverInventory, read_leftovers
from hermes_kawarimi.mapper import map_agent
from hermes_kawarimi.wizard import review

# Values that must never appear in a report line.
SECRETS = (
    "SECRET PROMPT",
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


def _six_jobs(home: Path) -> None:
    (home / "cron").mkdir()
    (home / "cron" / "jobs.json").write_text(
        json.dumps(
            [
                {
                    "name": f"job-{index}",
                    "prompt": "SECRET PROMPT",
                    "delivery": {"chat": "chat-123"},
                    "headers": {"Authorization": "Bearer LEAK"},
                }
                for index in range(6)
            ]
        ),
        encoding="utf-8",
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
        self.assertEqual(inventory.schedules.entries, ["one", "two"])

    def test_a_wrapped_job_list_is_accepted(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = _home(tmp)
            (home / "cron").mkdir()
            (home / "cron" / "jobs.json").write_text(
                json.dumps({"jobs": [{"name": "one"}, {"name": "two"}]}),
                encoding="utf-8",
            )
            inventory = read_leftovers(home)
        self.assertEqual(inventory.schedules.items, 2)

    def test_an_unreadable_store_is_not_an_empty_one(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = _home(tmp)
            (home / "cron").mkdir()
            (home / "cron" / "jobs.json").write_text("{not json", encoding="utf-8")
            inventory = read_leftovers(home)
        self.assertEqual(inventory.schedules.items, 0)
        self.assertEqual(inventory.schedules.unreadable, 1)
        self.assertIn("could not be read", _report(inventory))

    def test_an_absent_store_reports_nothing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            inventory = read_leftovers(_home(tmp))
        self.assertEqual(inventory.present, ())
        self.assertIn("nothing found", _report(inventory))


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
        self.assertIn("2 attachment media files found · 0 copied · 2 need re-linking", report)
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
        with tempfile.TemporaryDirectory() as tmp:
            home = _home(tmp)
            (home / "cron").mkdir()
            (home / "cron" / "jobs.json").write_text(
                json.dumps([{"name": "[bold red]pwned[/bold red]"}]), encoding="utf-8"
            )
            report = _report(read_leftovers(home))
        self.assertIn(r"\[bold red\]pwned\[/bold red\]", report)
        self.assertNotIn("- [bold red]pwned", report)


class WizardDecisionTest(unittest.TestCase):
    def test_leftovers_become_decisions(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = _home(tmp)
            _six_jobs(home)
            mapped = map_agent(extract(str(home)))
        result = review(mapped)
        self.assertTrue(result.ok)
        self.assertTrue(
            any("6 cron schedules found · 0 activated · 6 need review" in d
                for d in result.decisions)
        )

    def test_a_home_without_leftovers_adds_no_decision(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            mapped = map_agent(extract(str(_home(tmp))))
        self.assertEqual(review(mapped).decisions, [])

    def test_the_inventory_survives_the_map(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = _home(tmp)
            _six_jobs(home)
            snap = extract(str(home))
        self.assertIsNotNone(snap.leftovers)
        self.assertEqual(map_agent(snap).leftovers, snap.leftovers)


class CliPreviewTest(unittest.TestCase):
    """inspect and the dry run must show the same summary as the wizard."""

    def _run(self, argv: list[str]) -> str:
        from unittest import mock

        from hermes_kawarimi import cli

        lines: list[str] = []
        with mock.patch.object(cli, "out", side_effect=lambda msg="": lines.append(str(msg))):
            code = cli.main(argv)
        self.assertEqual(code, 0)
        return "\n".join(lines)

    def _six_job_home(self) -> str:
        tmp = self.enterContext(tempfile.TemporaryDirectory())
        home = _home(tmp)
        _six_jobs(home)
        return str(home)

    def test_inspect_reports_every_job(self) -> None:
        report = self._run(["inspect", "--source", self._six_job_home()])
        self.assertIn("What stays behind", report)
        self.assertIn("6 cron schedules found · 0 activated · 6 need review", report)
        for index in range(6):
            self.assertIn(f"job-{index}", report)

    def test_dry_run_import_reports_every_job(self) -> None:
        report = self._run(
            ["import", "--source", self._six_job_home(), "--tenant", "kageho"]
        )
        self.assertIn("6 cron schedules found · 0 activated · 6 need review", report)
        self.assertIn("DRY RUN", report)

    def test_the_counts_are_not_buried_in_the_warning_list(self) -> None:
        report = self._run(["inspect", "--source", self._six_job_home()])
        self.assertNotIn("Warnings", report)


if __name__ == "__main__":
    unittest.main()
