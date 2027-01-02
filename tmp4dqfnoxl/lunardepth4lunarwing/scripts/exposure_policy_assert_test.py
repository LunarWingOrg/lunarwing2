#!/usr/bin/env python3

import importlib.util
import shutil
import tempfile
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location("exposure_policy_assert", Path(__file__).with_name("exposure_policy_assert.py"))
assert SPEC is not None and SPEC.loader is not None
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


class ExposurePolicyTests(unittest.TestCase):
    def test_current_lane_passes_source_policy(self):
        root = Path(__file__).parents[1]
        MODULE.source_policy(root)

    def test_unconfined_or_keyed_overlay_fails(self):
        root = Path(__file__).parents[1]
        with tempfile.TemporaryDirectory() as directory:
            clone = Path(directory) / "lane"
            shutil.copytree(root, clone, ignore=shutil.ignore_patterns("node_modules", "*.js", "__pycache__"))
            overlay = clone / "config/lunarwing-lane.patch.yml"
            text = overlay.read_text(encoding="utf-8")
            overlay.write_text(text.replace("mode: workspace-write", "mode: danger-full-access"), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "missing mode: workspace-write|danger-full-access"):
                MODULE.source_policy(clone)
            overlay.write_text(text + "\nLUNARDEPTH_API_KEY: planted\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "LUNARDEPTH_API_KEY"):
                MODULE.source_policy(clone)

    def test_runtime_stage_keeping_bundled_npm_fails(self):
        root = Path(__file__).parents[1]
        with tempfile.TemporaryDirectory() as directory:
            clone = Path(directory) / "lane"
            shutil.copytree(root, clone, ignore=shutil.ignore_patterns("node_modules", "*.js", "__pycache__"))
            dockerfile = clone / "Dockerfile"
            text = dockerfile.read_text(encoding="utf-8")
            dockerfile.write_text(text.replace(
                "rm -rf /usr/local/lib/node_modules/npm /usr/local/bin/npm /usr/local/bin/npx",
                "true"), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "npm"):
                MODULE.source_policy(clone)


class HealthBindTests(unittest.TestCase):
    """WI#1131: the health listener is unauthenticated; pin both bind halves.

    The pre-fix assert passed on a lane whose health_server.py defaulted
    --host to 0.0.0.0 and whose launcher passed no --host, and it still passed
    with the launcher forced to --host 0.0.0.0. Each leg below is a negative
    control for one half, so a gate that goes blind again fails here.
    """

    def setUp(self):
        self.root = Path(__file__).parents[1]
        self.clone = Path(self.enterContext(tempfile.TemporaryDirectory())) / "lane"
        shutil.copytree(
            self.root, self.clone,
            ignore=shutil.ignore_patterns("node_modules", "*.js", "__pycache__"),
        )
        self.server = self.clone / "health_server.py"
        self.split = self.clone / "entrypoint-split.sh"

    def rewrite(self, path: Path, old: str, new: str) -> None:
        text = path.read_text(encoding="utf-8")
        self.assertIn(old, text, f"fixture drifted: {path.name} no longer has {old!r}")
        path.write_text(text.replace(old, new), encoding="utf-8")

    def test_routable_parser_default_fails(self):
        self.rewrite(self.server, '--host", default="127.0.0.1"', '--host", default="0.0.0.0"')
        with self.assertRaisesRegex(ValueError, "must default to loopback"):
            MODULE.source_policy(self.clone)

    def test_routable_launch_flag_fails(self):
        self.rewrite(self.split, "--host 127.0.0.1 --port", "--host 0.0.0.0 --port")
        with self.assertRaisesRegex(ValueError, r"--host 127\.0\.0\.1"):
            MODULE.source_policy(self.clone)

    def test_case4_default_fixed_but_launcher_routable_fails(self):
        """The WI's 'made WORSE' shape: the pre-fix assert exited 0 on this."""
        self.rewrite(self.split, "--host 127.0.0.1 --port", "--host 0.0.0.0 --port")
        with self.assertRaisesRegex(ValueError, r"--host 127\.0\.0\.1"):
            MODULE.source_policy(self.clone)

    def test_missing_launch_flag_fails(self):
        self.rewrite(self.split, "--host 127.0.0.1 --port", "--port")
        with self.assertRaisesRegex(ValueError, r"--host 127\.0\.0\.1"):
            MODULE.source_policy(self.clone)

    def test_commented_out_launch_fails(self):
        self.rewrite(self.split, '/usr/bin/python3 "$APP_DIR/health_server.py"', '# /usr/bin/python3 "$APP_DIR/health_server.py"')
        with self.assertRaisesRegex(ValueError, "no launcher in the lane starts"):
            MODULE.source_policy(self.clone)

    def test_new_unpinned_launcher_fails(self):
        extra = self.clone / "entrypoint-extra.sh"
        text = self.split.read_text(encoding="utf-8").replace("--host 127.0.0.1 --port", "--port")
        extra.write_text(text, encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "entrypoint-extra.sh"):
            MODULE.source_policy(self.clone)

    def test_dispatcher_and_sourced_library_are_not_findings(self):
        # entrypoint.sh only execs entrypoint-split.sh and entrypoint-split.sh
        # sources entrypoint-task-setup.sh; neither carries a launch line, and
        # the unmodified lane must still pass.
        MODULE.source_policy(self.clone)


if __name__ == "__main__":
    unittest.main()
