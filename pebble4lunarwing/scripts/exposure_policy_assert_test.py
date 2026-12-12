#!/usr/bin/env python3
"""Regression checks for the Pebble exposure policy assert (WI#1131, WI#1143)."""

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
        self.dockerfile = self.clone / "Dockerfile"
        self.compose = self.clone / "docker-compose.yml"
        self.env_example = self.clone / ".env.example"
        self.entrypoint = self.clone / "entrypoint.sh"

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
        self.rewrite(self.dockerfile, "http://127.0.0.1:8443/health", "http://0.0.0.0:8443/health")
        with self.assertRaisesRegex(ValueError, "HEALTHCHECK"):
            MODULE.source_policy(self.clone)


class HealthBindEnvTests(unittest.TestCase):
    """WI#1143: the WI#1131 gate read source only, so every surface that can
    deliver HEALTH_BIND_HOST into the image republished the unauthenticated
    listener with the gate green. Each leg is one delivery surface."""

    def setUp(self):
        self.root = Path(__file__).parents[1]
        self.clone = Path(self.enterContext(tempfile.TemporaryDirectory())) / "lane"
        shutil.copytree(
            self.root, self.clone,
            ignore=shutil.ignore_patterns("target", "__pycache__"),
        )

    def rewrite(self, path: Path, old: str, new: str) -> None:
        text = path.read_text(encoding="utf-8")
        self.assertIn(old, text, f"fixture drifted: {path.name} no longer has {old!r}")
        path.write_text(text.replace(old, new), encoding="utf-8")

    def test_current_lane_passes_source_policy(self):
        MODULE.source_policy(self.root)

    def test_dockerfile_env_republishing_the_listener_fails(self):
        self.rewrite(
            self.clone / "Dockerfile",
            "    HEALTH_PORT=8443 \\",
            "    HEALTH_PORT=8443 \\\n    HEALTH_BIND_HOST=0.0.0.0 \\",
        )
        with self.assertRaisesRegex(ValueError, r"Dockerfile: HEALTH_BIND_HOST='0\.0\.0\.0'"):
            MODULE.source_policy(self.clone)

    def test_compose_env_republishing_the_listener_fails(self):
        self.rewrite(
            self.clone / "docker-compose.yml",
            "      - HEALTH_PORT=8443",
            "      - HEALTH_PORT=8443\n      - HEALTH_BIND_HOST=0.0.0.0",
        )
        with self.assertRaisesRegex(
            ValueError, r"docker-compose\.yml: HEALTH_BIND_HOST='0\.0\.0\.0'"
        ):
            MODULE.source_policy(self.clone)

    def test_entrypoint_export_republishing_the_listener_fails(self):
        entrypoint = self.clone / "entrypoint.sh"
        entrypoint.write_text(
            "export HEALTH_BIND_HOST=0.0.0.0\n" + entrypoint.read_text(encoding="utf-8"),
            encoding="utf-8",
        )
        with self.assertRaisesRegex(ValueError, r"entrypoint\.sh: HEALTH_BIND_HOST='0\.0\.0\.0'"):
            MODULE.source_policy(self.clone)

    def test_env_example_republishing_the_listener_fails(self):
        self.rewrite(
            self.clone / ".env.example",
            "HEALTH_BIND_HOST=127.0.0.1",
            "HEALTH_BIND_HOST=0.0.0.0",
        )
        with self.assertRaisesRegex(ValueError, r"\.env\.example: HEALTH_BIND_HOST='0\.0\.0\.0'"):
            MODULE.source_policy(self.clone)

    def test_loopback_env_values_still_pass(self):
        self.rewrite(
            self.clone / ".env.example",
            "HEALTH_BIND_HOST=127.0.0.1",
            "HEALTH_BIND_HOST=localhost",
        )
        MODULE.source_policy(self.clone)

    def test_dockerfile_legacy_env_space_form_fails(self):
        # WI#1145 (a): `ENV HEALTH_BIND_HOST 0.0.0.0` has no '=' or ':', so
        # the old BIND_HOST_ENV never matched and the gate stayed green.
        self.rewrite(
            self.clone / "Dockerfile",
            "HEALTH_PORT=8443",
            "HEALTH_PORT=8443\nENV HEALTH_BIND_HOST 0.0.0.0",
        )
        with self.assertRaisesRegex(ValueError, r"Dockerfile: HEALTH_BIND_HOST='0\.0\.0\.0'"):
            MODULE.source_policy(self.clone)

    def test_dockerfile_legacy_env_space_form_loopback_passes(self):
        # The widened regex must not reject the legacy form when it is safe.
        self.rewrite(
            self.clone / "Dockerfile",
            "HEALTH_PORT=8443",
            "HEALTH_PORT=8443\nENV HEALTH_BIND_HOST 127.0.0.1",
        )
        MODULE.source_policy(self.clone)

    def test_new_launcher_republishing_the_listener_fails(self):
        # WI#1145 (c): ENV_SURFACES hardcoded two launcher names, so a third
        # entrypoint*.sh carrying the variable was invisible.
        (self.clone / "entrypoint-extra.sh").write_text(
            "#!/bin/sh\nexport HEALTH_BIND_HOST=0.0.0.0\n", encoding="utf-8"
        )
        with self.assertRaisesRegex(
            ValueError, r"entrypoint-extra\.sh: HEALTH_BIND_HOST='0\.0\.0\.0'"
        ):
            MODULE.source_policy(self.clone)

    def test_commented_out_routable_value_is_not_a_delivery_surface(self):
        # WI#1145 minor: the raw regex made a commented example fail the gate,
        # so the lane could not document the variable it deliberately allows.
        self.rewrite(
            self.clone / ".env.example",
            "# HEALTH_BIND_HOST_ALLOW_ROUTABLE=1",
            "# HEALTH_BIND_HOST_ALLOW_ROUTABLE=1\n"
            "# e.g. HEALTH_BIND_HOST=0.0.0.0 (refused at startup, WI#1143)",
        )
        MODULE.source_policy(self.clone)


class HealthBindDefaultTests(unittest.TestCase):
    """WI#1143 leg N: no variable is needed at all. A default synthesized one
    layer above bind_addr_for leaves BIND_CALL, LOOPBACK_FALLBACK and
    ROUTABLE_BIND all satisfied while publishing a routable listener."""

    def setUp(self):
        self.root = Path(__file__).parents[1]
        self.clone = Path(self.enterContext(tempfile.TemporaryDirectory())) / "lane"
        shutil.copytree(
            self.root, self.clone,
            ignore=shutil.ignore_patterns("target", "__pycache__"),
        )
        self.health_rs = self.clone / "src/health.rs"

    def rewrite(self, path: Path, old: str, new: str) -> None:
        text = path.read_text(encoding="utf-8")
        self.assertIn(old, text, f"fixture drifted: {path.name} no longer has {old!r}")
        path.write_text(text.replace(old, new), encoding="utf-8")

    def test_synthesized_routable_default_fails(self):
        self.rewrite(
            self.health_rs,
            'let raw = std::env::var("HEALTH_BIND_HOST").ok();',
            'let raw = std::env::var("HEALTH_BIND_HOST").ok()\n'
            '        .or_else(|| Some("0.0.0.0".to_string()));',
        )
        with self.assertRaisesRegex(ValueError, "synthesizes a default"):
            MODULE.source_policy(self.clone)

    def test_routable_host_string_literal_fails(self):
        self.rewrite(
            self.health_rs,
            'let raw = std::env::var("HEALTH_BIND_HOST").ok();',
            'let raw = std::env::var("HEALTH_BIND_HOST").ok()'
            '.or(Some("0.0.0.0".to_string()));',
        )
        with self.assertRaisesRegex(ValueError, "routable health bind host"):
            MODULE.source_policy(self.clone)

    def test_routable_fallback_still_fails(self):
        # The pre-existing WI#1131 negative control must stay red.
        self.rewrite(self.health_rs, "IpAddr::from([127, 0, 0, 1])", "IpAddr::from([0, 0, 0, 0])")
        with self.assertRaisesRegex(ValueError, "routable health bind literal"):
            MODULE.source_policy(self.clone)

    def test_constructor_synthesized_routable_default_fails(self):
        # WI#1145 (b): a routable default built as a constructor carries no
        # string literal, so ROUTABLE_HOST was silent and the old 600-char
        # pre-call window never reached it.
        self.rewrite(
            self.health_rs,
            "    checked_bind_addr(bind_addr_for(raw.as_deref(), health_port))\n",
            "    let addr = bind_addr_for(raw.as_deref(), health_port);\n"
            "    if raw.is_none() {\n"
            "        return SocketAddr::new(\n"
            "            std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),\n"
            "            health_port,\n"
            "        );\n"
            "    }\n"
            "    checked_bind_addr(addr)\n",
        )
        with self.assertRaisesRegex(ValueError, "builds a routable health bind"):
            MODULE.source_policy(self.clone)

    def test_early_return_ahead_of_the_refusal_fails(self):
        # WI#1145: the refusal is the only backstop for the tenant-owned
        # pebble.env, and the synthesized-default shape returned before it ran.
        self.rewrite(
            self.health_rs,
            "    checked_bind_addr(bind_addr_for(raw.as_deref(), health_port))\n",
            "    if raw.is_none() {\n"
            "        return SocketAddr::new(std::net::IpAddr::from([127, 0, 0, 1]), health_port);\n"
            "    }\n"
            "    checked_bind_addr(bind_addr_for(raw.as_deref(), health_port))\n",
        )
        with self.assertRaisesRegex(ValueError, "returns before the routable-bind refusal"):
            MODULE.source_policy(self.clone)

    def test_unrelated_handler_returns_are_out_of_scope(self):
        # The refusal pin is scoped to the brace-matched bind_addr body; the
        # request handler's `return Ok(..)` must not trip it.
        self.rewrite(
            self.health_rs,
            '"/ready" => {',
            '"/ready" => {\n            return Ok(response(http::StatusCode::OK, Bytes::new()));',
        )
        MODULE.source_policy(self.clone)


if __name__ == "__main__":
    unittest.main()
