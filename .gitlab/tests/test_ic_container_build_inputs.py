#!/usr/bin/env python3
"""WI#1349: the ic container recipes must stage every local build input.

`ic/Dockerfile` and `ic/Dockerfile.test` build the workspace from the `ic/`
build context. A registry cache cannot supply a filesystem path, so a recipe
that omits `vendor/`, `patches/`, `.cargo/config.toml` or a compile-time
include fails to build from a clean checkout. `Dockerfile.worker` copies the
whole filtered context and has separate checks.

These tests drive the real checker and pin that it fails on each omitted
family, so the guard cannot silently stop detecting them.
"""

import contextlib
import importlib.util
import io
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
    @classmethod
    def setUpClass(cls):
        cls.groups = checker.required_inputs(ROOT / "ic")

    def test_both_recipes_stage_every_required_input(self):
        for recipe in RECIPES:
            with self.subTest(recipe=recipe):
                missing = checker.check_recipe(ROOT / recipe, self.groups)
                self.assertEqual(missing, [], f"{recipe} omits required build inputs")

    def test_native_build_tools_must_be_installed_in_the_builder(self):
        """Bookworm's cmake only recommends make. Both profiles build libsignal."""
        with tempfile.TemporaryDirectory() as tmp:
            for recipe in RECIPES:
                text = (ROOT / recipe).read_text(encoding="utf-8")
                builder, runtime = text.split("FROM debian:", 1)
                path = pathlib.Path(tmp) / pathlib.Path(recipe).name
                for package in ("make", "cmake"):
                    with self.subTest(recipe=recipe, package=package):
                        # Leave the other package in place and install this one too late.
                        broken = builder.replace(f" {package} ", " ")
                        self.assertNotEqual(builder, broken)
                        path.write_text(
                            f"{broken}FROM debian:{runtime}\nRUN apt-get install {package}\n",
                            encoding="utf-8",
                        )
                        missing = checker.check_recipe(path, {})
                        self.assertTrue(any(msg.startswith(package + " ") for msg in missing), missing)

    def test_only_the_source_config_is_copied_for_locked_offline_resolution(self):
        for recipe in RECIPES:
            with self.subTest(recipe=recipe):
                rules = checker.parse_copy_rules(ROOT / recipe)
                self.assertTrue(checker.is_staged(".cargo/config.toml", rules))
                self.assertFalse(checker.is_staged(".cargo/credentials.toml", rules))
                text = (ROOT / recipe).read_text(encoding="utf-8")
                command = next(line for line in text.splitlines() if line.startswith("RUN cargo build "))
                self.assertIn("--locked", command.split())
                self.assertIn("--offline", command.split())

    def test_copy_must_reach_the_workspace_before_cargo_resolves(self):
        copy = "COPY vendor/ vendor/"
        for recipe in RECIPES:
            text = (ROOT / recipe).read_text(encoding="utf-8")
            removed = text.replace(copy, "")
            cases = {
                "after build": removed.replace("# Stage 2:", f"{copy}\n# Stage 2:"),
                "runtime only": removed + f"\n{copy}\n",
                "after metadata": text.replace(copy, f"RUN cargo metadata --locked\n{copy}"),
                "wrong destination": text.replace(copy, "COPY vendor/ unused/"),
                "wrong workdir": text.replace(copy, f"WORKDIR /tmp\n{copy}\nWORKDIR /app"),
                "cross-stage": text.replace(copy, "COPY --from=other vendor/ vendor/"),
            }
            for name, changed in cases.items():
                with self.subTest(recipe=recipe, case=name):
                    rules = checker.parse_copy_rules_from_text(changed)
                    missing = checker.missing_inputs(rules, self.groups)
                    self.assertTrue(any("vendor/libsignal-protocol/Cargo.toml" in msg for msg in missing))

    def test_file_directory_and_absolute_copy_destinations(self):
        rules = checker.parse_copy_rules_from_text(
            "FROM rust AS builder\nWORKDIR /app\n"
            "COPY Cargo.toml Cargo.lock ./\n"
            "COPY .cargo/config.toml /app/.cargo/\n"
            "COPY vendor /app/vendor\n"
            "COPY deploy/config.toml /app/\n"
            "COPY skills/ /other/skills/\n"
            "RUN cargo build\n"
        )
        for path in ("Cargo.toml", "Cargo.lock", ".cargo/config.toml", "vendor/dep/Cargo.toml"):
            self.assertTrue(checker.is_staged(path, rules), path)
        for path in ("deploy/config.toml", "skills/x/SKILL.md"):
            self.assertFalse(checker.is_staged(path, rules), path)

    def test_every_input_family_is_non_empty(self):
        """A derivation that finds nothing would make the guard pass vacuously."""
        for reason, paths in self.groups.items():
            with self.subTest(reason=reason):
                self.assertTrue(paths, f"no inputs derived for {reason}")

    def test_derivation_covers_the_known_local_dependency_inputs(self):
        staged = {path for paths in self.groups.values() for path in paths}
        for expected in (
            ".cargo/config.toml",
            "vendor/libsignal-protocol/Cargo.toml",
            "vendor/libsignal-protocol-sys/Cargo.toml",
            "patches/reqwest/Cargo.toml",
            "patches/monty/Cargo.toml",
            "patches/wasmtime-internal-cache/Cargo.toml",
            "patches/eventsource-stream/Cargo.toml",
            "crates/lunarwing_health_metrics/Cargo.toml",
            "providers.json",
            "benches/safety_check.rs",
            "examples/pg_tls_probe.rs",
            "config/hooks/coordination.hook.json",
            "systemd/lunarwing.openrc",
            "deploy/config.toml",
            "skills/delegation/SKILL.md",
            "registry/_bundles.json",
            "migrations/V1__initial.sql",
        ):
            with self.subTest(expected=expected):
                self.assertIn(expected, staged)

    def test_test_only_includes_are_not_required(self):
        """`tools-src/` is dockerignored; only `#[cfg(test)]` code reads it."""
        includes = set(self.groups["compile-time includes"])
        self.assertFalse(
            [path for path in includes if path.startswith("tools-src/")],
            "a test-only include leaked into the production requirement set",
        )

    def test_recipe_missing_vendor_and_patches_is_rejected(self):
        for recipe in RECIPES:
            with self.subTest(recipe=recipe):
                text = (ROOT / recipe).read_text(encoding="utf-8")
                rules = checker.parse_copy_rules_from_text(text)
                pruned = [
                    (sources, dest)
                    for sources, dest in rules
                    if not any(s.split("/")[0] in ("vendor", "patches", ".cargo") for s in sources)
                ]
                missing = checker.missing_inputs(pruned, self.groups)
                for prefix in ("vendor/", "patches/", ".cargo/config.toml"):
                    self.assertTrue(any(msg.startswith(prefix) for msg in missing), prefix)

    def test_recipe_missing_a_compile_time_include_is_rejected(self):
        text = (ROOT / "ic/Dockerfile").read_text(encoding="utf-8")
        rules = checker.parse_copy_rules_from_text(text)
        pruned = [
            (sources, dest)
            for sources, dest in rules
            if not any(s.rstrip("/").startswith("deploy") for s in sources)
        ]
        missing = checker.missing_inputs(pruned, self.groups)
        self.assertTrue(
            any("deploy/config.toml" in entry for entry in missing),
            f"dropping deploy/ went undetected: {missing}",
        )

    def test_recipe_missing_a_declared_target_is_rejected(self):
        """Cargo fails to parse the manifest when a declared target file is absent."""
        text = (ROOT / "ic/Dockerfile").read_text(encoding="utf-8")
        rules = checker.parse_copy_rules_from_text(text)
        pruned = [(sources, dest) for sources, dest in rules if "examples/" not in sources]
        missing = checker.missing_inputs(pruned, self.groups)
        self.assertTrue(
            any("examples/pg_tls_probe.rs" in entry for entry in missing),
            f"dropping examples/ went undetected: {missing}",
        )

    def test_whole_context_copy_satisfies_every_input(self):
        """`COPY . .` (the worker recipe's shape) stages everything."""
        rules = [(["."], ".")]
        self.assertEqual(checker.missing_inputs(rules, self.groups), [])

    def test_ignored_files_inside_copied_directories_are_rejected(self):
        patterns = checker.dockerignore_patterns(ROOT / "ic")
        for recipe in RECIPES:
            rules = checker.parse_copy_rules(ROOT / recipe)
            for pattern, expected in (
                (".cargo/config.toml", ".cargo/config.toml"),
                ("vendor/libsignal-protocol/Cargo.toml", "vendor/libsignal-protocol/Cargo.toml"),
                ("vendor/libsignal-protocol-sys/", "vendor/libsignal-protocol-sys/Cargo.toml"),
                ("skills/delegation/SKILL.md", "skills/delegation/SKILL.md"),
                ("**/SKILL.md", "skills/delegation/SKILL.md"),
                ("registry/tools/*.json", "registry/tools/gitlab.json"),
                ("migrations/*.sql", "migrations/V1__initial.sql"),
            ):
                with self.subTest(recipe=recipe, pattern=pattern):
                    missing = checker.missing_inputs(rules, self.groups, [*patterns, pattern])
                    self.assertTrue(any(msg.startswith(expected + " ") and "excluded" in msg for msg in missing))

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
            ".cargo/config.toml": False,
            ".cargo/credentials.toml": True,
            ".cargo/registry/cache/example": True,
            ".env": True,
        }
        for path, expected in cases.items():
            with self.subTest(path=path):
                self.assertEqual(checker.dockerignore_excludes(path, patterns), expected)

    def test_no_required_input_is_excluded_by_the_committed_dockerignore(self):
        patterns = checker.dockerignore_patterns(ROOT / "ic")
        for path in sorted({p for paths in self.groups.values() for p in paths}):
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
            (ic / "vendor/libsignal-protocol-sys").mkdir()
            (ic / "patches/reqwest").mkdir(parents=True)
            (ic / "benches").mkdir()
            (ic / "src").mkdir()
            (ic / "skills").mkdir()
            (ic / "registry").mkdir()
            (ic / ".cargo/config.toml").write_text("", encoding="utf-8")
            (ic / "vendor/libsignal-protocol/Cargo.toml").write_text(
                '[dependencies.libsignal-protocol-sys]\npath = "../libsignal-protocol-sys"\n',
                encoding="utf-8",
            )
            (ic / "skills/sample").mkdir()
            for name in ("vendor/libsignal-protocol-sys/Cargo.toml", "patches/reqwest/Cargo.toml",
                         "Cargo.lock", "build.rs", "src/lib.rs", "skills/sample/SKILL.md",
                         "registry/_bundles.json"):
                (ic / name).touch()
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
                    "FROM scratch AS builder",
                    "RUN apt-get install cmake make",
                    "WORKDIR /app",
                    "COPY Cargo.toml Cargo.lock build.rs ./",
                    "COPY .cargo/config.toml .cargo/config.toml",
                    "COPY vendor/ vendor/",
                    "COPY patches/ patches/",
                    "COPY src/ src/",
                    "COPY benches/ benches/",
                    "COPY deploy/ deploy/",
                    "COPY skills/ skills/",
                    "COPY registry/ registry/",
                    "RUN cargo build --release --bin lunarwing",
                ]
            )
            for recipe in RECIPES:
                (root / recipe).write_text(complete, encoding="utf-8")
            self.assertEqual(checker.main(["--repo-root", str(root)]), 0)

            (root / "ic/Dockerfile").write_text(
                complete.replace("COPY vendor/ vendor/\n", ""),
                encoding="utf-8",
            )
            with contextlib.redirect_stderr(io.StringIO()) as errors:
                self.assertEqual(checker.main(["--repo-root", str(root)]), 1)
            self.assertIn("ic/Dockerfile: vendor/libsignal-protocol-sys/Cargo.toml", errors.getvalue())
            self.assertNotIn("ic/Dockerfile.test:", errors.getvalue())
            (root / "ic/Dockerfile").write_text(complete, encoding="utf-8")
            (ic / ".cargo/config.toml").unlink()
            with contextlib.redirect_stderr(io.StringIO()) as errors:
                self.assertEqual(checker.main(["--repo-root", str(root)]), 1)
            self.assertIn(".cargo/config.toml: required file missing", errors.getvalue())


if __name__ == "__main__":
    unittest.main()
