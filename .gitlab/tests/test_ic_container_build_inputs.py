#!/usr/bin/env python3
"""WI#1349: the ic container recipes must stage every local build input.

`ic/Dockerfile` and `ic/Dockerfile.test` build the workspace from the `ic/`
build context. A registry cache cannot supply a filesystem path, so a recipe
that omits `vendor/`, `patches/`, `.cargo/config.toml` or a compile-time
include fails to build from a clean checkout. `Dockerfile.worker` copies the
whole context and cannot omit a path, so the worker-image checks never saw
this class of defect.

These tests drive the real checker and pin that it fails on each omitted
family, so the guard cannot silently stop detecting them.
"""

import importlib.util
import pathlib

import tempfile
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[2]


def load_module(name: str, path: pathlib.Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


checker = load_module(
    "check_ic_container_build_inputs",
    ROOT / ".gitlab/scripts/check-ic-container-build-inputs.py",
)

RECIPES = ("ic/Dockerfile", "ic/Dockerfile.test")


class ContainerBuildInputTests(unittest.TestCase):
    def test_both_recipes_stage_every_required_input(self):
        groups = checker.required_inputs(ROOT / "ic")
        for recipe in RECIPES:
            with self.subTest(recipe=recipe):
                missing = checker.check_recipe(ROOT / recipe, groups)
                self.assertEqual(missing, [], f"{recipe} omits required build inputs")

    def test_every_input_family_is_non_empty(self):
        """A derivation that finds nothing would make the guard pass vacuously."""
        groups = checker.required_inputs(ROOT / "ic")
        for reason, paths in groups.items():
            with self.subTest(reason=reason):
                self.assertTrue(paths, f"no inputs derived for {reason}")

    def test_derivation_covers_the_known_local_dependency_inputs(self):
        groups = checker.required_inputs(ROOT / "ic")
        staged = {path for paths in groups.values() for path in paths}
        for expected in (
            ".cargo",
            "vendor/libsignal-protocol",
            "patches/reqwest",
            "patches/monty",
            "patches/wasmtime-internal-cache",
            "patches/eventsource-stream",
            "providers.json",
            "benches/safety_check.rs",
            "examples/pg_tls_probe.rs",
            "config/hooks/coordination.hook.json",
            "systemd/lunarwing.openrc",
            "deploy/config.toml",
            "skills",
        ):
            with self.subTest(expected=expected):
                self.assertIn(expected, staged)

    def test_test_only_includes_are_not_required(self):
        """`tools-src/` is dockerignored; only `#[cfg(test)]` code reads it."""
        groups = checker.required_inputs(ROOT / "ic")
        includes = set(groups["compile-time includes"])
        self.assertFalse(
            [path for path in includes if path.startswith("tools-src/")],
            "a test-only include leaked into the production requirement set",
        )

    def test_recipe_missing_vendor_and_patches_is_rejected(self):
        groups = checker.required_inputs(ROOT / "ic")
        for recipe in RECIPES:
            with self.subTest(recipe=recipe):
                text = (ROOT / recipe).read_text(encoding="utf-8")
                rules = checker.parse_copy_rules_from_text(text)
                pruned = [
                    (sources, dest)
                    for sources, dest in rules
                    if not any(s.rstrip("/") in ("vendor", "patches", ".cargo") for s in sources)
                ]
                missing = checker.missing_inputs(pruned, groups)
                self.assertTrue(missing, "dropping vendor/patches/.cargo went undetected")

    def test_recipe_missing_a_compile_time_include_is_rejected(self):
        groups = checker.required_inputs(ROOT / "ic")
        text = (ROOT / "ic/Dockerfile").read_text(encoding="utf-8")
        rules = checker.parse_copy_rules_from_text(text)
        pruned = [
            (sources, dest)
            for sources, dest in rules
            if not any(s.rstrip("/").startswith("deploy") for s in sources)
        ]
        missing = checker.missing_inputs(pruned, groups)
        self.assertTrue(
            any("deploy/config.toml" in entry for entry in missing),
            f"dropping deploy/ went undetected: {missing}",
        )

    def test_recipe_missing_a_declared_target_is_rejected(self):
        """Cargo fails to parse the manifest when a declared target file is absent."""
        groups = checker.required_inputs(ROOT / "ic")
        text = (ROOT / "ic/Dockerfile").read_text(encoding="utf-8")
        rules = checker.parse_copy_rules_from_text(text)
        pruned = [(sources, dest) for sources, dest in rules if "examples/" not in sources]
        missing = checker.missing_inputs(pruned, groups)
        self.assertTrue(
            any("examples/pg_tls_probe.rs" in entry for entry in missing),
            f"dropping examples/ went undetected: {missing}",
        )

    def test_whole_context_copy_satisfies_every_input(self):
        """`COPY . .` (the worker recipe's shape) stages everything."""
        groups = checker.required_inputs(ROOT / "ic")
        rules = [(["."], ".")]
        self.assertEqual(checker.missing_inputs(rules, groups), [])

    def test_required_input_excluded_by_dockerignore_is_rejected(self):
        """AC2: staging a path is not enough if .dockerignore removes it."""
        groups = {"compile-time includes": ["deploy/workspace-template/AGENTS.md"]}
        rules = [(["deploy/workspace-template/"], "deploy/workspace-template/")]
        self.assertEqual(checker.missing_inputs(rules, groups, []), [])
        self.assertEqual(
            checker.missing_inputs(rules, groups, ["deploy/workspace-template/"]),
            ["deploy/workspace-template/AGENTS.md (compile-time includes; "
             "excluded by .dockerignore)"],
        )

    def test_dockerignore_matching_follows_docker_semantics(self):
        """`*` does not cross `/`, so bare patterns are root-anchored.

        These are the cases that decide whether the templates, the skills and
        `vendor/cc/src/target` survive `ic/.dockerignore`; each was confirmed
        against podman's own context filtering.
        """
        patterns = checker.dockerignore_patterns(ROOT / "ic")
        cases = {
            "README.md": True,
            "CLAUDE.md": False,
            "deploy/workspace-template/AGENTS.md": False,
            "skills/cavepony/SKILL.md": False,
            "vendor/libsignal-protocol": False,
            "vendor/cc/src/target": False,
            "src/main.rs": False,
            "patches/reqwest/Cargo.toml": False,
            "tools-src/gotify/gotify.capabilities.json": True,
            "bridges/xmpp-bridge/target/n.rs": True,
            "channels-src/darkirc/target/n.rs": True,
            "channels-src/darkirc/darkirc.capabilities.json": False,
            "target-build/.rustc_info.json": True,
            "src/__pycache__/x.pyc": True,
            ".env": True,
        }
        for path, expected in cases.items():
            with self.subTest(path=path):
                self.assertEqual(checker.dockerignore_excludes(path, patterns), expected)

    def test_no_required_input_is_excluded_by_the_committed_dockerignore(self):
        groups = checker.required_inputs(ROOT / "ic")
        patterns = checker.dockerignore_patterns(ROOT / "ic")
        for path in sorted({p for paths in groups.values() for p in paths}):
            with self.subTest(path=path):
                self.assertFalse(
                    checker.dockerignore_excludes(path, patterns),
                    f"{path} is excluded from the build context by .dockerignore",
                )

    def test_cli_passes_on_the_committed_tree(self):
        self.assertEqual(checker.main(["--repo-root", str(ROOT)]), 0)

    def test_cli_fails_when_a_recipe_omits_vendor(self):
        """End to end on a synthetic tree, so the guard's own wiring is covered.

        A real `ic/` copy would be tens of gigabytes; the checker only reads
        the manifest, the Rust sources and the recipes, so a minimal tree with
        one input from each family exercises the same code path.
        """
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            ic = root / "ic"
            (ic / ".cargo").mkdir(parents=True)
            (ic / "vendor/libsignal-protocol").mkdir(parents=True)
            (ic / "patches/reqwest").mkdir(parents=True)
            (ic / "benches").mkdir()
            (ic / "src").mkdir()
            (ic / "skills").mkdir()
            (ic / "registry").mkdir()
            (ic / ".cargo/config.toml").write_text("", encoding="utf-8")
            (ic / "src/main.rs").write_text(
                'const CFG: &str = include_str!("../deploy/config.toml");\n',
                encoding="utf-8",
            )
            (ic / "deploy").mkdir()
            (ic / "deploy/config.toml").write_text("", encoding="utf-8")
            (ic / "benches/safety_check.rs").write_text("", encoding="utf-8")
            (ic / "Cargo.toml").write_text(
                "[package]\n"
                'name = "lunarwing"\n'
                'version = "0.0.0"\n'
                'edition = "2024"\n'
                "\n"
                "[dependencies]\n"
                'libsignal-protocol = { path = "vendor/libsignal-protocol" }\n'
                "\n"
                "[patch.crates-io]\n"
                'reqwest = { path = "patches/reqwest" }\n'
                "\n"
                "[[bench]]\n"
                'name = "safety_check"\n'
                "harness = false\n",
                encoding="utf-8",
            )

            complete = "\n".join(
                [
                    "FROM scratch",
                    "COPY .cargo/ .cargo/",
                    "COPY vendor/ vendor/",
                    "COPY patches/ patches/",
                    "COPY src/ src/",
                    "COPY benches/ benches/",
                    "COPY deploy/ deploy/",
                    "COPY skills/ skills/",
                    "COPY registry/ registry/",
                ]
            )
            for recipe in RECIPES:
                (root / recipe).write_text(complete, encoding="utf-8")
            self.assertEqual(checker.main(["--repo-root", str(root)]), 0)

            (root / "ic/Dockerfile").write_text(
                complete.replace("COPY vendor/ vendor/\n", ""),
                encoding="utf-8",
            )
            self.assertEqual(checker.main(["--repo-root", str(root)]), 1)


if __name__ == "__main__":
    unittest.main()
