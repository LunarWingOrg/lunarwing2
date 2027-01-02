#!/usr/bin/env python3
"""WI#1127 negative controls for the kimi exposure-policy assert.

The gate is only worth having if it is not always-green, so every leg the
#1127 study-lane verification measured is reproduced here against a throwaway
copy of the real lane:

======  ===========================================  ==========
leg     mutation                                    expectation
======  ===========================================  ==========
A       none (the real lane)                        passes
B       ``--host`` default back to ``0.0.0.0``       fails
C       ``entrypoint.sh`` drops ``--host``          fails
D       ``entrypoint-split.sh`` drops ``--host``     fails
E       ``health_server.py`` removed                 fails
F       new launcher ``entrypoint-foo.sh`` added     fails
        without ``--host`` (discovery blind spot)
G       ``entrypoint-split.sh`` deleted              fails
        (missing-launcher blind spot)
======  ===========================================  ==========

Legs F and G are the ones the opencode2 ``check_health_bind`` cannot catch.
"""

import importlib.util
import shutil
import tempfile
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location(
    "exposure_policy_assert", Path(__file__).with_name("exposure_policy_assert.py")
)
assert SPEC is not None and SPEC.loader is not None
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)

LANE = Path(__file__).resolve().parents[1]
# The lane copy only needs the two files the check reads plus the launchers.
COPY_PATTERNS = shutil.ignore_patterns("node_modules", "__pycache__", "*.js")


class KimiExposurePolicyTests(unittest.TestCase):
    def clone(self, directory: str) -> Path:
        clone = Path(directory) / "lane"
        shutil.copytree(LANE, clone, ignore=COPY_PATTERNS)
        return clone

    def test_real_lane_passes(self) -> None:
        """Leg A: the current, correct kimi lane is green."""
        MODULE.assert_policy(LANE)

    def test_routable_default_fails(self) -> None:
        """Leg B: a regression to 0.0.0.0 in the parser default fails."""
        with tempfile.TemporaryDirectory() as directory:
            clone = self.clone(directory)
            server = clone / "health_server.py"
            text = server.read_text(encoding="utf-8")
            server.write_text(
                text.replace('default="127.0.0.1"', 'default="0.0.0.0"'),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(MODULE.PolicyViolation, "0\\.0\\.0\\.0"):
                MODULE.assert_policy(clone)

    def test_missing_host_default_fails(self) -> None:
        """An explicit --host default may not be dropped entirely."""
        with tempfile.TemporaryDirectory() as directory:
            clone = self.clone(directory)
            server = clone / "health_server.py"
            text = server.read_text(encoding="utf-8")
            server.write_text(
                text.replace(
                    '    parser.add_argument("--host", default="127.0.0.1", '
                    'help="Bind address (default 127.0.0.1)")\n',
                    "",
                ),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(MODULE.PolicyViolation, "explicit --host default"):
                MODULE.assert_policy(clone)

    def test_entrypoint_drops_host_flag_fails(self) -> None:
        """Leg C: entrypoint.sh omitting --host fails and names the line."""
        with tempfile.TemporaryDirectory() as directory:
            clone = self.clone(directory)
            launcher = clone / "entrypoint.sh"
            text = launcher.read_text(encoding="utf-8")
            launcher.write_text(
                text.replace("health_server.py --host 127.0.0.1 ", "health_server.py "),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(MODULE.PolicyViolation, "entrypoint\\.sh"):
                MODULE.assert_policy(clone)

    def test_split_entrypoint_drops_host_flag_fails(self) -> None:
        """Leg D: entrypoint-split.sh omitting --host fails and names the line."""
        with tempfile.TemporaryDirectory() as directory:
            clone = self.clone(directory)
            launcher = clone / "entrypoint-split.sh"
            text = launcher.read_text(encoding="utf-8")
            launcher.write_text(
                text.replace("health_server.py --host 127.0.0.1 ", "health_server.py "),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(MODULE.PolicyViolation, "entrypoint-split\\.sh"):
                MODULE.assert_policy(clone)

    def test_missing_health_server_fails(self) -> None:
        """Leg E: an unreadable health_server.py fails instead of passing."""
        with tempfile.TemporaryDirectory() as directory:
            clone = self.clone(directory)
            (clone / "health_server.py").unlink()
            with self.assertRaisesRegex(MODULE.PolicyViolation, "unreadable"):
                MODULE.assert_policy(clone)

    def test_new_launcher_without_host_flag_fails(self) -> None:
        """Leg F: a launcher added later is discovered, not skipped."""
        with tempfile.TemporaryDirectory() as directory:
            clone = self.clone(directory)
            (clone / "entrypoint-foo.sh").write_text(
                "#!/usr/bin/env bash\n"
                '/usr/bin/python3 "$APP_DIR"/health_server.py --port "$HEALTH_PORT" &\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(MODULE.PolicyViolation, "entrypoint-foo\\.sh"):
                MODULE.assert_policy(clone)

    def test_new_launcher_with_host_flag_passes(self) -> None:
        """The discovery leg must not be always-red either."""
        with tempfile.TemporaryDirectory() as directory:
            clone = self.clone(directory)
            (clone / "entrypoint-foo.sh").write_text(
                "#!/usr/bin/env bash\n"
                '/usr/bin/python3 "$APP_DIR"/health_server.py '
                '--host 127.0.0.1 --port "$HEALTH_PORT" &\n',
                encoding="utf-8",
            )
            MODULE.assert_policy(clone)

    def test_deleted_expected_launcher_fails(self) -> None:
        """Leg G: a deleted launcher fails instead of narrowing the gate."""
        with tempfile.TemporaryDirectory() as directory:
            clone = self.clone(directory)
            (clone / "entrypoint-split.sh").unlink()
            with self.assertRaisesRegex(
                MODULE.PolicyViolation, "entrypoint-split\\.sh.*unreadable"
            ):
                MODULE.assert_policy(clone)

    def test_expected_launcher_without_health_server_fails(self) -> None:
        """An expected launcher that stops starting the server fails."""
        with tempfile.TemporaryDirectory() as directory:
            clone = self.clone(directory)
            launcher = clone / "entrypoint-split.sh"
            text = launcher.read_text(encoding="utf-8")
            launcher.write_text(
                "\n".join(
                    line
                    for line in text.splitlines()
                    if "health_server.py" not in line
                ),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(MODULE.PolicyViolation, "starts no health_server"):
                MODULE.assert_policy(clone)

    def test_commented_out_launch_does_not_count(self) -> None:
        """A commented-out launch satisfies neither half of the pin."""
        with tempfile.TemporaryDirectory() as directory:
            clone = self.clone(directory)
            launcher = clone / "entrypoint.sh"
            text = launcher.read_text(encoding="utf-8")
            launcher.write_text(
                text.replace(
                    "as_task /usr/bin/python3 /app/health_server.py",
                    "# as_task /usr/bin/python3 /app/health_server.py",
                ),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(MODULE.PolicyViolation, "starts no health_server"):
                MODULE.assert_policy(clone)

    def test_mentions_that_are_not_launches_are_ignored(self) -> None:
        """A log/echo mention of health_server.py is not a launch line."""
        with tempfile.TemporaryDirectory() as directory:
            clone = self.clone(directory)
            (clone / "entrypoint-foo.sh").write_text(
                "#!/usr/bin/env bash\n"
                'echo "starting health_server.py on 127.0.0.1"\n',
                encoding="utf-8",
            )
            MODULE.assert_policy(clone)


if __name__ == "__main__":
    unittest.main()
