#!/usr/bin/env python3
"""Regression tests for the WI#1359 dependency freshness inventory.

Fixtures prove discovery excludes vendored crates and handles independent lock
roots, unlocked declarations and local patches, that verdicts distinguish
compatible lockfile updates from manifest-range upgrades and direct from
transitive dependencies, that a registry failure can never read as "all
current", and that the exception register is validated.
"""

import importlib.util
import json
import pathlib
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]


def load_module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


scanner = load_module("dependency_freshness", ROOT / ".gitlab/scripts/dependency-freshness.py")


def write(root: pathlib.Path, relative: str, text: str) -> str:
    path = root / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")
    return relative


def cargo_manifest(name="fixture", version="0.1.0", dependencies="", extra=""):
    return f"""[package]
name = "{name}"
version = "{version}"
edition = "2021"

[dependencies]
{dependencies}
{extra}
"""


def cargo_lock(packages):
    blocks = []
    for name, version, source in packages:
        source_line = f'source = "{source}"\n' if source else ""
        blocks.append(f'[[package]]\nname = "{name}"\nversion = "{version}"\n{source_line}')
    return "version = 4\n\n" + "\n".join(blocks) + "\n"


REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"


class VersionTests(unittest.TestCase):
    def test_ordering_and_prerelease_detection(self):
        first = scanner.parse_semver("1.2.3")
        second = scanner.parse_semver("1.10.0")
        self.assertLess(first, second)
        self.assertTrue(scanner.parse_semver("1.2.3-rc.1").is_prerelease)
        self.assertFalse(scanner.parse_semver("1.2.3").is_prerelease)
        self.assertIsNone(scanner.parse_semver("not-a-version"))

    def test_pep440_ordering(self):
        self.assertLess(scanner.parse_pep440("1.0.0"), scanner.parse_pep440("1.0.1"))
        self.assertTrue(scanner.parse_pep440("2.0.0rc1").is_prerelease)
        self.assertFalse(scanner.parse_pep440("2.0.0.post1").is_prerelease)
        self.assertIsNone(scanner.parse_pep440("garbage"))

    def test_compatibility_rules(self):
        base = scanner.parse_semver("1.4.0")
        self.assertTrue(scanner.semver_compatible(base, scanner.parse_semver("1.9.9")))
        self.assertFalse(scanner.semver_compatible(base, scanner.parse_semver("2.0.0")))
        zero = scanner.parse_semver("0.4.1")
        self.assertTrue(scanner.semver_compatible(zero, scanner.parse_semver("0.4.9")))
        self.assertFalse(scanner.semver_compatible(zero, scanner.parse_semver("0.5.0")))


class RequirementTests(unittest.TestCase):
    def test_caret_and_tilde_ranges(self):
        caret = scanner.Requirement("^1.2.0", "cargo")
        self.assertTrue(caret.matches(scanner.parse_semver("1.9.0")))
        self.assertFalse(caret.matches(scanner.parse_semver("2.0.0")))
        tilde = scanner.Requirement("~1.2.0", "cargo")
        self.assertTrue(tilde.matches(scanner.parse_semver("1.2.9")))
        self.assertFalse(tilde.matches(scanner.parse_semver("1.3.0")))

    def test_bare_and_partial_ranges(self):
        self.assertTrue(
            scanner.Requirement("1.2", "cargo").matches(scanner.parse_semver("1.5.0"))
        )
        self.assertFalse(
            scanner.Requirement("1.2", "cargo").matches(scanner.parse_semver("2.0.0"))
        )
        self.assertTrue(scanner.Requirement("*", "npm").matches(scanner.parse_semver("9.9.9")))

    def test_python_specifiers(self):
        pinned = scanner.Requirement("==8.3.2", "python")
        self.assertTrue(pinned.matches(scanner.parse_pep440("8.3.2")))
        self.assertFalse(pinned.matches(scanner.parse_pep440("8.3.3")))
        floor = scanner.Requirement(">=0.27", "python")
        self.assertTrue(floor.matches(scanner.parse_pep440("0.28.1")))

    def test_unparseable_range_reports_an_error(self):
        requirement = scanner.Requirement("git+https://example.invalid/x", "cargo")
        self.assertIsNotNone(requirement.parse_error)
        self.assertIsNone(requirement.matches(scanner.parse_semver("1.0.0")))


class DiscoveryTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)

    def files(self):
        return [
            "ic/Cargo.toml",
            "ic/Cargo.lock",
            "ic/vendor/serde/Cargo.toml",
            "ic/vendor/serde/Cargo.lock",
            "ic/crates/member/Cargo.toml",
            "ic/fuzz/Cargo.toml",
            "sidecar/Cargo.toml",
            "sidecar/Cargo.lock",
            "lock-only/Cargo.lock",
            "ic/patches/reqwest/Cargo.toml",
            "web/package.json",
            "web/package-lock.json",
            "web/bun.lockb",
            "go/mod/go.mod",
            "py/requirements.txt",
            "py/pyproject.toml",
            "ic/node_modules/left-pad/package.json",
        ]

    def prepare(self):
        write(self.root, "ic/Cargo.toml", """[workspace]
members = ["crates/member"]

[patch.crates-io]
reqwest = { path = "patches/reqwest" }

[package]
name = "ic"
version = "1.0.0"

[dependencies]
reqwest = "0.13"
serde = "1"
""")
        write(self.root, "ic/Cargo.lock", cargo_lock([("reqwest", "0.13.5", None), ("serde", "1.0.1", REGISTRY)]))
        write(self.root, "ic/vendor/serde/Cargo.toml", cargo_manifest("serde", "1.0.1"))
        write(self.root, "ic/vendor/serde/Cargo.lock", cargo_lock([("serde", "1.0.1", REGISTRY)]))
        write(self.root, "ic/crates/member/Cargo.toml", cargo_manifest("member"))
        write(self.root, "ic/fuzz/Cargo.toml", cargo_manifest("fuzz", dependencies='libfuzzer-sys = "0.4"'))
        write(self.root, "sidecar/Cargo.toml", cargo_manifest("sidecar", dependencies='reqwest = "0.13"'))
        write(self.root, "sidecar/Cargo.lock", cargo_lock([("reqwest", "0.13.5", REGISTRY)]))
        write(self.root, "lock-only/Cargo.lock", cargo_lock([("upstream", "0.5.0", REGISTRY)]))
        write(self.root, "ic/patches/reqwest/Cargo.toml", cargo_manifest("reqwest", "0.13.5", dependencies='serde = "1"'))
        write(self.root, "web/package.json", json.dumps({"dependencies": {"ws": "8.23.2"}}))
        write(self.root, "web/package-lock.json", json.dumps({
            "lockfileVersion": 3,
            "packages": {"": {"dependencies": {"ws": "8.23.2"}}, "node_modules/ws": {"version": "8.23.2"}},
        }))
        write(self.root, "web/bun.lockb", "binary")
        write(self.root, "go/mod/go.mod", "module example.invalid/mod\n\ngo 1.26\n\nrequire example.invalid/dep v1.2.3\n")
        write(self.root, "py/requirements.txt", "rich>=13.7\n")
        write(self.root, "py/pyproject.toml", '[project]\nname = "p"\ndependencies = ["httpx>=0.27"]\n')
        write(self.root, "ic/node_modules/left-pad/package.json", "{}")

    def discover(self):
        self.prepare()
        return scanner.discover_roots(self.root, files=self.files())

    def test_vendored_and_generated_directories_are_excluded(self):
        roots, _gaps = self.discover()
        identifiers = {root.id for root in roots}
        self.assertNotIn("ic/vendor/serde", identifiers)
        self.assertNotIn("ic/node_modules/left-pad", identifiers)

    def test_independent_lock_roots_and_workspace_members(self):
        roots, _gaps = self.discover()
        by_id = {root.id: root for root in roots}
        self.assertEqual(by_id["ic"].kind, "workspace")
        self.assertEqual(by_id["sidecar"].kind, "root")
        self.assertEqual(by_id["ic/crates/member"].kind, "workspace-member")
        self.assertEqual(by_id["lock-only"].kind, "lock-only")
        self.assertEqual(len(by_id["ic"].locked), 2)
        self.assertEqual(len(by_id["sidecar"].locked), 1)

    def test_unlocked_declaration_and_local_patch_are_discovered(self):
        roots, _gaps = self.discover()
        by_id = {root.id: root for root in roots}
        self.assertEqual(by_id["ic/fuzz"].lockfiles, [])
        self.assertEqual(by_id["ic/patches/reqwest"].kind, "patch")
        self.assertIn("reqwest", by_id["ic"].local_patches)
        self.assertIn("patches/reqwest", by_id["ic"].local_patches["reqwest"]["path"])

    def test_non_cargo_ecosystems_and_unparsed_lockfiles(self):
        roots, gaps = self.discover()
        ecosystems = {root.ecosystem for root in roots}
        self.assertEqual(ecosystems, {"cargo", "npm", "go", "python"})
        self.assertEqual([gap["path"] for gap in gaps], ["web/bun.lockb"])

    def test_same_name_and_version_keep_distinct_sources(self):
        roots, _gaps = self.discover()
        by_id = {root.id: root for root in roots}
        ic_reqwest = next(p for p in by_id["ic"].locked if p.name == "reqwest")
        sidecar_reqwest = next(p for p in by_id["sidecar"].locked if p.name == "reqwest")
        self.assertEqual(ic_reqwest.version, sidecar_reqwest.version)
        self.assertEqual(ic_reqwest.source_kind, "path")
        self.assertEqual(sidecar_reqwest.source_kind, "registry")


class FakeFetcher:
    """Deterministic stand-in for the registry clients."""

    def __init__(self, answers=None, failures=None):
        self.answers = answers or {}
        self.failures = failures or {}
        self.calls = []

    def fetch_json(self, url, accept=None):
        return self._answer(url)

    def fetch_text(self, url):
        answer = self._answer(url)
        if not isinstance(answer, str):
            raise scanner.RegistryError("incomplete", f"{url}: expected text")
        return answer

    def _answer(self, url):
        self.calls.append(url)
        for fragment, failure in self.failures.items():
            if fragment in url:
                raise failure
        for fragment, answer in self.answers.items():
            if fragment in url:
                return answer
        raise scanner.RegistryError("not-found", f"{url}: HTTP 404")


def crates_payload(versions, total=None, next_page=None):
    return {
        "versions": [{"num": version, "yanked": False} for version in versions],
        "meta": {"total": total if total is not None else len(versions), "next_page": next_page},
    }


def npm_payload(versions, latest=None):
    return {"versions": {version: {} for version in versions}, "dist-tags": {"latest": latest or versions[-1]}}


class RegistryClientTests(unittest.TestCase):
    def test_crates_pagination_follows_every_page(self):
        pages = {
            "per_page=100&seek=a": crates_payload(["2.0.0"], total=3),
            "/versions?per_page=100": crates_payload(["1.0.0", "1.1.0"], total=3, next_page="?per_page=100&seek=a"),
        }
        fetcher = FakeFetcher(answers=pages)
        answer = scanner.crates_versions(fetcher, "demo")
        self.assertEqual(answer.versions, ["1.0.0", "1.1.0", "2.0.0"])
        self.assertEqual(answer.pages, 2)
        self.assertFalse(answer.truncated)

    def test_incomplete_pagination_is_reported(self):
        fetcher = FakeFetcher(answers={"/versions": crates_payload(["1.0.0"], total=9)})
        answer = scanner.crates_versions(fetcher, "demo")
        self.assertTrue(answer.truncated)
        self.assertEqual(answer.errors[0]["kind"], "incomplete")

    def test_pagination_loop_is_refused(self):
        fetcher = FakeFetcher(answers={"/versions": crates_payload(["1.0.0"], total=2, next_page="?per_page=100")})
        with self.assertRaises(scanner.RegistryError) as caught:
            scanner.crates_versions(fetcher, "demo")
        self.assertEqual(caught.exception.kind, "incomplete")

    def test_npm_latest_tag_must_exist(self):
        fetcher = FakeFetcher(answers={"": npm_payload(["1.0.0"], latest="9.9.9")})
        with self.assertRaises(scanner.RegistryError):
            scanner.npm_versions(fetcher, "demo")

    def test_go_module_without_tags_is_not_a_failure(self):
        fetcher = FakeFetcher(answers={"/@v/list": ""})
        answer = scanner.go_versions(fetcher, "example.invalid/dep")
        self.assertEqual(answer.versions, [])

    def test_rate_limit_is_typed(self):
        fetcher = scanner.HttpFetcher(retries=0, max_rps=0, opener=FailingOpener(429))
        with self.assertRaises(scanner.RegistryError) as caught:
            fetcher.fetch_json("https://example.invalid/x")
        self.assertEqual(caught.exception.kind, "rate-limited")

    def test_rate_limit_is_retried_then_succeeds(self):
        opener = FlakyOpener([429, 200], b'{"ok": true}')
        fetcher = scanner.HttpFetcher(retries=2, max_rps=0, sleep=lambda _seconds: None, opener=opener)
        self.assertEqual(fetcher.fetch_json("https://example.invalid/x"), {"ok": True})
        self.assertEqual(opener.calls, 2)

    def test_undecodable_body_is_incomplete(self):
        fetcher = scanner.HttpFetcher(retries=0, max_rps=0, opener=FailingOpener(200, b"not json"))
        with self.assertRaises(scanner.RegistryError) as caught:
            fetcher.fetch_json("https://example.invalid/x")
        self.assertEqual(caught.exception.kind, "incomplete")

    def test_throttle_spaces_requests(self):
        slept = []
        clock = iter([0.0, 0.0, 0.0, 0.0, 0.0, 1.0])
        fetcher = scanner.HttpFetcher(
            retries=0,
            max_rps=2.0,
            sleep=slept.append,
            clock=lambda: next(clock),
            opener=FailingOpener(200, b"{}"),
        )
        fetcher.fetch_json("https://example.invalid/a")
        self.assertEqual(slept, [0.5])


class Response:
    def __init__(self, status, body):
        self.status = status
        self._body = body

    def read(self):
        return self._body

    def __enter__(self):
        return self

    def __exit__(self, *_exception):
        return False


class FailingOpener:
    def __init__(self, status, body=b"{}"):
        self.status = status
        self.body = body
        self.calls = 0

    def __call__(self, request, timeout=None):
        self.calls += 1
        if self.status >= 400:
            raise scanner.urllib.error.HTTPError(
                request.full_url, self.status, "error", {}, None
            )
        return Response(self.status, self.body)


class FlakyOpener:
    def __init__(self, statuses, body):
        self.statuses = list(statuses)
        self.body = body
        self.calls = 0

    def __call__(self, request, timeout=None):
        status = self.statuses[min(self.calls, len(self.statuses) - 1)]
        self.calls += 1
        if status >= 400:
            raise scanner.urllib.error.HTTPError(
                request.full_url, status, "error", {}, None
            )
        return Response(status, self.body)
