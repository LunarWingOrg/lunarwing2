#!/usr/bin/env python3
"""Regression checks for the Pebble exposure policy assert (WI#1131)."""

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


class HealthBindTests(unittest.TestCase):
    """WI#1131: Pebble had no exposure assert at all, so this lane's health
    bind was entirely ungated. Each leg is a negative control for one way the
    listener can go routable again."""

    def setUp(self):
        self.root = Path(__file__).parents[1]
        self.clone = Path(self.enterContext(tempfile.TemporaryDirectory())) / "lane"
        shutil.copytree(
            self.root, self.clone,
            ignore=shutil.ignore_patterns("target", "__pycache__"),
        )
        self.main_rs = self.clone / "src/main.rs"
        self.health_rs = self.clone / "src/health.rs"

    def rewrite(self, path: Path, old: str, new: str) -> None:
        text = path.read_text(encoding="utf-8")
        self.assertIn(old, text, f"fixture drifted: {path.name} no longer has {old!r}")
        path.write_text(text.replace(old, new), encoding="utf-8")

    def test_current_lane_passes_source_policy(self):
        MODULE.source_policy(self.root)

    def test_hardcoded_routable_bind_fails(self):
        self.rewrite(
            self.main_rs,
            "let health_addr = health::bind_addr(config.health_port);",
            "let health_addr: std::net::SocketAddr = ([0, 0, 0, 0], config.health_port).into();",
        )
        with self.assertRaisesRegex(ValueError, "health::bind_addr"):
            MODULE.source_policy(self.clone)

    def test_routable_fallback_in_health_rs_fails(self):
        self.rewrite(self.health_rs, "IpAddr::from([127, 0, 0, 1])", "IpAddr::from([0, 0, 0, 0])")
        with self.assertRaisesRegex(ValueError, "routable health bind literal"):
            MODULE.source_policy(self.clone)

    def test_removed_loopback_fallback_fails(self):
        self.rewrite(self.health_rs, "IpAddr::from([127, 0, 0, 1])", "IpAddr::from([10, 0, 0, 1])")
        with self.assertRaisesRegex(ValueError, "loopback fallback"):
            MODULE.source_policy(self.clone)

    def test_routable_healthcheck_probe_fails(self):
        # The in-image probe must keep matching the loopback bind the pin
        # enforces, or a loopback-only listener reads as unhealthy.
        dockerfile = self.clone / "Dockerfile"
        self.rewrite(dockerfile, "http://127.0.0.1:8443/health", "http://0.0.0.0:8443/health")
        with self.assertRaisesRegex(ValueError, "HEALTHCHECK"):
            MODULE.source_policy(self.clone)


if __name__ == "__main__":
    unittest.main()
