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
        fragment = self._match(url, self.failures)
        if fragment is not None:
            raise self.failures[fragment]
        fragment = self._match(url, self.answers)
        if fragment is not None:
            return self.answers[fragment]
        raise scanner.RegistryError("not-found", f"{url}: HTTP 404")

    @staticmethod
    def _match(url, mapping):
        matches = [fragment for fragment in mapping if fragment in url]
        return max(matches, key=len) if matches else None


def crates_payload(versions, total=None, next_page=None):
    return {
        "versions": [{"num": version, "yanked": False} for version in versions],
        "meta": {"total": total if total is not None else len(versions), "next_page": next_page},
    }


def index_payload(versions, yanked=()):
    return "\n".join(
        json.dumps({"name": "demo", "vers": version, "yanked": version in yanked})
        for version in versions
    ) + "\n"


def index_key(name):
    return f"index.crates.io/{scanner._sparse_index_path(name)}"


def npm_payload(versions, latest=None):
    return {"versions": {version: {} for version in versions}, "dist-tags": {"latest": latest or versions[-1]}}


class SparseIndexTests(unittest.TestCase):
    """The crates.io sparse index is the primary source (WI#1359 speed)."""

    def index(self, versions, yanked=()):
        lines = [
            json.dumps({"name": "demo", "vers": version, "yanked": version in yanked})
            for version in versions
        ]
        return "\n".join(lines) + "\n"

    def test_index_path_layout(self):
        self.assertEqual(scanner._sparse_index_path("a"), "1/a")
        self.assertEqual(scanner._sparse_index_path("ab"), "2/ab")
        self.assertEqual(scanner._sparse_index_path("abc"), "3/a/abc")
        self.assertEqual(scanner._sparse_index_path("serde"), "se/rd/serde")
        self.assertEqual(scanner._sparse_index_path("Serde"), "se/rd/serde")

    def test_index_is_preferred_and_records_yanked(self):
        fetcher = FakeFetcher(
            answers={"index.crates.io/de/mo/demo": self.index(["1.0.0", "1.1.0"], yanked={"1.0.0"})}
        )
        answer = scanner.crates_versions(fetcher, "demo")
        self.assertEqual(answer.versions, ["1.0.0", "1.1.0"])
        self.assertEqual(answer.yanked, {"1.0.0"})
        self.assertEqual(answer.pages, 1)
        self.assertEqual(answer.errors, [])
        self.assertTrue(all("index.crates.io" in url for url in fetcher.calls))

    def test_api_is_the_fallback_when_the_index_fails(self):
        fetcher = FakeFetcher(
            answers={"api/v1/crates": crates_payload(["1.0.0", "1.1.0"])},
            failures={"index.crates.io": scanner.RegistryError("network", "index down")},
        )
        answer = scanner.crates_versions(fetcher, "demo")
        self.assertEqual(answer.versions, ["1.0.0", "1.1.0"])
        self.assertEqual(answer.errors[0]["kind"], "degraded")

    def test_missing_crate_is_not_retried_against_the_api(self):
        fetcher = FakeFetcher(
            failures={"index.crates.io": scanner.RegistryError("not-found", "404")}
        )
        with self.assertRaises(scanner.RegistryError) as caught:
            scanner.crates_versions(fetcher, "demo")
        self.assertEqual(caught.exception.kind, "not-found")
        self.assertEqual(len(fetcher.calls), 1)

    def test_malformed_index_line_is_incomplete(self):
        fetcher = FakeFetcher(answers={"index.crates.io/de/mo/demo": "{not json}\n"})
        with self.assertRaises(scanner.RegistryError) as caught:
            scanner._crates_from_index(fetcher, "demo")
        self.assertEqual(caught.exception.kind, "incomplete")

    def test_empty_index_answer_is_incomplete(self):
        fetcher = FakeFetcher(answers={"index.crates.io/de/mo/demo": "\n"})
        with self.assertRaises(scanner.RegistryError) as caught:
            scanner._crates_from_index(fetcher, "demo")
        self.assertEqual(caught.exception.kind, "incomplete")

    def test_malformed_index_falls_back_to_the_api(self):
        fetcher = FakeFetcher(
            answers={
                "index.crates.io/de/mo/demo": "{not json}\n",
                "/versions": crates_payload(["1.0.0"]),
            }
        )
        answer = scanner.crates_versions(fetcher, "demo")
        self.assertEqual(answer.versions, ["1.0.0"])
        self.assertEqual(answer.errors[0]["kind"], "degraded")
        self.assertIn("incomplete", answer.errors[0]["message"])


class RegistryClientTests(unittest.TestCase):
    def test_crates_pagination_follows_every_page(self):
        pages = {
            "versions?per_page=100&seek=a": crates_payload(["2.0.0"], total=3),
            "/versions?per_page=100": crates_payload(
                ["1.0.0", "1.1.0"], total=3, next_page="?per_page=100&seek=a"
            ),
        }
        fetcher = FakeFetcher(answers=pages)
        answer = scanner._crates_from_api(fetcher, "demo")
        self.assertEqual(answer.versions, ["1.0.0", "1.1.0", "2.0.0"])
        self.assertEqual(answer.pages, 2)
        self.assertFalse(answer.truncated)

    def test_incomplete_pagination_is_reported(self):
        fetcher = FakeFetcher(answers={"/versions": crates_payload(["1.0.0"], total=9)})
        answer = scanner._crates_from_api(fetcher, "demo")
        self.assertTrue(answer.truncated)
        self.assertEqual(answer.errors[0]["kind"], "incomplete")

    def test_pagination_loop_is_refused(self):
        fetcher = FakeFetcher(answers={"/versions": crates_payload(["1.0.0"], total=2, next_page="?per_page=100")})
        with self.assertRaises(scanner.RegistryError) as caught:
            scanner._crates_from_api(fetcher, "demo")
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
        fetcher = scanner.HttpFetcher(scanner.FetcherTuning(retries=0, max_rps=0, opener=FailingOpener(429)))
        with self.assertRaises(scanner.RegistryError) as caught:
            fetcher.fetch_json("https://example.invalid/x")
        self.assertEqual(caught.exception.kind, "rate-limited")

    def test_rate_limit_is_retried_then_succeeds(self):
        opener = FlakyOpener([429, 200], b'{"ok": true}')
        fetcher = scanner.HttpFetcher(
            scanner.FetcherTuning(retries=2, max_rps=0, sleep=lambda _seconds: None, opener=opener)
        )
        self.assertEqual(fetcher.fetch_json("https://example.invalid/x"), {"ok": True})
        self.assertEqual(opener.calls, 2)

    def test_rate_limit_cools_down_the_whole_host(self):
        slept = []
        clock = iter([0.0] * 20)
        opener = FailingOpener(429)
        fetcher = scanner.HttpFetcher(
            scanner.FetcherTuning(
                retries=0,
                max_rps=0,
                cooldown=30.0,
                sleep=slept.append,
                clock=lambda: next(clock),
                opener=opener,
            )
        )
        with self.assertRaises(scanner.RegistryError):
            fetcher.fetch_json("https://crates.io/api/v1/crates/a/versions")
        with self.assertRaises(scanner.RegistryError):
            fetcher.fetch_text("https://crates.io/api/v1/crates/b/versions")
        self.assertIn(30.0, slept)

    def test_undecodable_body_is_incomplete(self):
        fetcher = scanner.HttpFetcher(
            scanner.FetcherTuning(retries=0, max_rps=0, opener=FailingOpener(200, b"not json"))
        )
        with self.assertRaises(scanner.RegistryError) as caught:
            fetcher.fetch_json("https://example.invalid/x")
        self.assertEqual(caught.exception.kind, "incomplete")

    def test_throttle_spaces_requests(self):
        slept = []
        clock = iter([0.0, 0.0, 0.0, 0.0, 0.0, 1.0])
        fetcher = scanner.HttpFetcher(
            scanner.FetcherTuning(
                retries=0,
                max_rps=2.0,
                sleep=slept.append,
                clock=lambda: next(clock),
                opener=FailingOpener(200, b"{}"),
            )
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


class VerdictTests(unittest.TestCase):
    """End-to-end verdicts over a fixture tree with a fake registry."""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        write(self.root, "ic/Cargo.toml", """[workspace]

[patch.crates-io]
reqwest = { path = "patches/reqwest" }

[package]
name = "ic"
version = "1.0.0"

[dependencies]
reqwest = "0.13"
serde = "1"
pinned = "=2.0.0"
current = "1.0"
""")
        write(self.root, "ic/patches/reqwest/LUNARWING-PATCH.md", "# patch\n")
        write(self.root, "ic/patches/reqwest/Cargo.toml", cargo_manifest("reqwest", "0.13.5"))
        write(self.root, "ic/Cargo.lock", cargo_lock([
            ("reqwest", "0.13.5", None),
            ("serde", "1.0.1", REGISTRY),
            ("pinned", "2.0.0", REGISTRY),
            ("current", "1.0.0", REGISTRY),
            ("current", "0.9.0", REGISTRY),
            ("transitive", "0.4.0", REGISTRY),
            ("transitive", "0.5.0", REGISTRY),
            ("fresh", "1.0.0", REGISTRY),
        ]))
        write(self.root, "web/package.json", json.dumps({"dependencies": {"ws": "8.23.2"}}))
        write(self.root, "web/package-lock.json", json.dumps({
            "lockfileVersion": 3,
            "packages": {"node_modules/ws": {"version": "8.23.2"}},
        }))
        self.files = [
            "ic/Cargo.toml",
            "ic/Cargo.lock",
            "ic/patches/reqwest/Cargo.toml",
            "web/package.json",
            "web/package-lock.json",
        ]

    def scan(self, answers, failures=None, register=None):
        options = scanner.ScanOptions(
            register=register or [],
            scanned_at="2027-01-02T00:00:00+00:00",
            files=self.files,
        )
        report = scanner.scan(
            self.root, FakeFetcher(answers=answers, failures=failures), options
        )
        by_name = {}
        for entry in report["entries"]:
            if entry["root"] == "ic":
                by_name[entry["name"]] = entry
        return report, by_name

    def answers(self):
        return {
            index_key("serde"): index_payload(["1.0.0", "1.0.1", "1.1.0", "2.0.0"]),
            index_key("pinned"): index_payload(["2.0.0", "2.1.0"]),
            index_key("current"): index_payload(["1.0.0"]),
            index_key("transitive"): index_payload(["0.4.0", "0.4.9", "0.5.0", "0.6.0"]),
            index_key("reqwest"): index_payload(["0.13.5", "0.13.9", "0.14.0"]),
            index_key("fresh"): index_payload(["1.0.0"]),
            "registry.npmjs.org/ws": npm_payload(["8.23.2", "8.23.4"]),
        }

    def test_new_dependency_reports_a_compatible_update(self):
        _report, entries = self.scan(self.answers())
        serde = entries["serde"]
        self.assertEqual(serde["status"], "compatible-update")
        self.assertEqual(serde["relationship"], "direct")
        analysis = serde["locked_analysis"][0]
        self.assertEqual(analysis["latest_compatible"], "1.1.0")
        self.assertEqual(analysis["latest_breaking"], "2.0.0")

    def test_yanked_locked_version_is_flagged(self):
        answers = self.answers()
        answers[index_key("fresh")] = index_payload(["1.0.0", "1.0.1"], yanked={"1.0.0"})
        _report, entries = self.scan(answers)
        self.assertTrue(entries["fresh"]["locked_analysis"][0]["yanked"])

    def test_pinned_manifest_range_is_a_breaking_upgrade(self):
        _report, entries = self.scan(self.answers())
        pinned = entries["pinned"]
        self.assertEqual(pinned["status"], "breaking-upgrade")
        self.assertEqual(pinned["locked_analysis"][0]["latest_compatible"], None)
        self.assertEqual(pinned["locked_analysis"][0]["latest_breaking"], "2.1.0")
        self.assertTrue(pinned["manifest_upgrade_available"])

    def test_current_dependency_reports_no_update(self):
        _report, entries = self.scan(self.answers())
        self.assertEqual(entries["current"]["status"], "current")
        self.assertEqual(entries["fresh"]["status"], "current")

    def test_duplicate_pin_does_not_make_a_current_dependency_stale(self):
        answers = self.answers()
        answers[index_key("current")] = index_payload(["0.9.0", "1.0.0", "1.0.1"])
        report, entries = self.scan(answers)
        current = entries["current"]
        self.assertEqual(current["status"], "compatible-update")
        by_version = {item["version"]: item for item in current["locked_analysis"]}
        self.assertTrue(by_version["0.9.0"]["duplicate"])
        self.assertIs(by_version["0.9.0"]["in_declared_range"], False)
        self.assertFalse(by_version["1.0.0"]["duplicate"])
        self.assertEqual(by_version["1.0.0"]["latest_compatible"], "1.0.1")
        self.assertEqual(report["summary"]["duplicate_lock_versions"], 1)

    def test_duplicate_pin_alone_leaves_the_entry_current(self):
        answers = self.answers()
        answers[index_key("current")] = index_payload(["0.9.0", "1.0.0"])
        report, entries = self.scan(answers)
        self.assertEqual(entries["current"]["status"], "current")
        self.assertEqual(report["summary"]["outdated_duplicate_versions"], 1)

    def test_duplicate_versions_are_reported_separately(self):
        _report, entries = self.scan(self.answers())
        transitive = entries["transitive"]
        self.assertEqual(transitive["relationship"], "transitive")
        self.assertEqual(len(transitive["locked_analysis"]), 2)
        by_version = {item["version"]: item for item in transitive["locked_analysis"]}
        self.assertEqual(by_version["0.4.0"]["latest_compatible"], "0.4.9")
        self.assertEqual(by_version["0.4.0"]["latest_breaking"], "0.6.0")
        self.assertEqual(by_version["0.5.0"]["latest_compatible"], None)
        self.assertEqual(by_version["0.5.0"]["latest_breaking"], "0.6.0")

    def test_local_patch_keeps_its_provenance_and_is_resolved(self):
        _report, entries = self.scan(self.answers())
        reqwest = entries["reqwest"]
        self.assertTrue(reqwest["patched"])
        self.assertEqual(reqwest["source"], "path-patch")
        self.assertEqual(reqwest["locked_analysis"][0]["latest_compatible"], "0.13.9")
        self.assertTrue(any("patched by" in note for note in reqwest["notes"]))

    def test_registry_failure_never_reads_as_current(self):
        report, entries = self.scan(
            self.answers(),
            failures={"serde": scanner.RegistryError("network", "boom")},
        )
        self.assertFalse(report["complete"])
        self.assertEqual(len(report["registry_errors"]), 1)
        self.assertEqual(entries["serde"]["status"], "unresolved")
        self.assertEqual(report["summary"]["current"], 2)

    def test_incomplete_registry_answer_withholds_the_verdict(self):
        answers = self.answers()
        del answers[index_key("serde")]
        answers["/crates/serde/versions"] = crates_payload(["1.0.1"], total=7)
        report, entries = self.scan(
            answers,
            failures={index_key("serde"): scanner.RegistryError("network", "index down")},
        )
        self.assertFalse(report["complete"])
        self.assertEqual(entries["serde"]["status"], "unresolved")
        self.assertEqual(len(report["incomplete_answers"]), 1)
        self.assertEqual(len(report["degraded_sources"]), 1)

    def test_deferred_and_held_entries_carry_their_register_record(self):
        register = [
            {
                "name": "serde",
                "ecosystem": "cargo",
                "root": "ic",
                "source": "*",
                "action": "defer",
                "owner": "core",
                "rationale": "vendored patch re-base",
                "recheck": "2027-04-01",
                "work_item": "#1350",
            },
            {
                "name": "pinned",
                "ecosystem": "cargo",
                "root": "*",
                "source": "*",
                "action": "hold",
                "owner": "core",
                "rationale": "API break",
                "recheck": "2027-04-01",
                "work_item": "#1351",
            },
        ]
        report, entries = self.scan(self.answers(), register=register)
        self.assertEqual(entries["serde"]["status"], "deferred")
        self.assertEqual(entries["serde"]["register"]["work_item"], "#1350")
        self.assertEqual(entries["pinned"]["status"], "held")
        self.assertEqual(report["summary"]["deferred"], 1)
        self.assertEqual(report["summary"]["held"], 1)
        self.assertEqual(report["register"]["overdue"], [])

    def test_overdue_register_entry_is_reported(self):
        register = [{
            "name": "serde",
            "ecosystem": "cargo",
            "root": "*",
            "source": "*",
            "action": "defer",
            "owner": "core",
            "rationale": "vendored patch re-base",
            "recheck": "2026-01-01",
            "work_item": "#1350",
        }]
        report, _entries = self.scan(self.answers(), register=register)
        self.assertEqual(len(report["register"]["overdue"]), 1)

    def test_offline_run_is_never_complete(self):
        options = scanner.ScanOptions(
            scanned_at="2027-01-02T00:00:00+00:00",
            max_age_days=14,
            files=self.files,
        )
        report = scanner.scan(self.root, None, options)
        self.assertFalse(report["complete"])
        self.assertTrue(report["offline"])
        self.assertEqual(report["summary"]["current"], 0)

    def test_empty_selection_is_a_discovery_failure(self):
        with self.assertRaises(scanner.ScannerError):
            scanner.scan(
                self.root,
                FakeFetcher(answers=self.answers()),
                scanner.ScanOptions(
                    scanned_at="2027-01-02T00:00:00+00:00",
                    files=self.files,
                    ecosystems=["cargo"],
                    roots=["does-not-exist"],
                ),
            )

    def test_every_tracked_package_file_is_grouped_or_a_gap(self):
        report, _entries = self.scan(self.answers())
        self.assertEqual(report["ungrouped_files"], [])
        grouped = set()
        for root in report["roots"]:
            grouped.update(root["grouped_files"])
            grouped.update(root["manifests"])
            grouped.update(root["lockfiles"])
        self.assertIn("ic/Cargo.toml", grouped)
        self.assertIn("web/package-lock.json", grouped)

    def test_filtered_scan_does_not_claim_the_whole_tree(self):
        report = scanner.scan(
            self.root,
            FakeFetcher(answers=self.answers()),
            scanner.ScanOptions(
                scanned_at="2027-01-02T00:00:00+00:00",
                files=self.files,
                roots=["web"],
            ),
        )
        self.assertEqual(report["ungrouped_files"], [])
        self.assertTrue(report["complete"])
        self.assertEqual([root["id"] for root in report["roots"]], ["web"])

    def test_ungrouped_tracked_file_makes_the_report_incomplete(self):
        # A tracked manifest git lists but that is absent from the checkout
        # (a sparse checkout, a half-applied filter) must not be swallowed.
        report = scanner.scan(
            self.root,
            FakeFetcher(answers=self.answers()),
            scanner.ScanOptions(
                scanned_at="2027-01-02T00:00:00+00:00",
                files=self.files + ["orphan/Cargo.toml"],
            ),
        )
        self.assertEqual(report["ungrouped_files"], ["orphan/Cargo.toml"])
        self.assertFalse(report["complete"])

    def test_report_is_deterministic_apart_from_its_timestamp(self):
        first, _ = self.scan(self.answers())
        second, _ = self.scan(self.answers())
        first.pop("scanned_at")
        second.pop("scanned_at")
        self.assertEqual(first, second)

    def test_npm_lock_root_is_classified(self):
        report, _entries = self.scan(self.answers())
        web = next(entry for entry in report["entries"] if entry["root"] == "web")
        self.assertEqual(web["name"], "ws")
        self.assertEqual(web["status"], "compatible-update")
        self.assertEqual(web["locked_analysis"][0]["latest_compatible"], "8.23.4")


class RegisterTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)

    def register(self, entries):
        path = self.root / "register.json"
        path.write_text(json.dumps({"exceptions": entries}), encoding="utf-8")
        return path

    def valid_entry(self, **overrides):
        entry = {
            "name": "serde",
            "ecosystem": "cargo",
            "action": "defer",
            "owner": "core",
            "rationale": "vendored patch",
            "recheck": "2027-04-01",
            "work_item": "#1350",
        }
        entry.update(overrides)
        return entry

    def test_missing_field_is_refused(self):
        for field in ("owner", "rationale", "recheck", "work_item"):
            entry = self.valid_entry()
            entry[field] = ""
            with self.assertRaises(scanner.RegisterError):
                scanner.load_register(self.root, self.register([entry]))

    def test_unparseable_recheck_date_is_refused(self):
        with self.assertRaises(scanner.RegisterError):
            scanner.load_register(self.root, self.register([self.valid_entry(recheck="soon")]))

    def test_duplicate_entry_is_refused(self):
        path = self.register([self.valid_entry(), self.valid_entry()])
        with self.assertRaises(scanner.RegisterError):
            scanner.load_register(self.root, path)

    def test_wildcard_root_matches_every_root(self):
        entries = scanner.load_register(self.root, self.register([self.valid_entry()]))
        candidate = {"ecosystem": "cargo", "name": "serde", "root": "anything", "source": "registry"}
        self.assertTrue(scanner.register_match(entries[0], candidate))

    def test_narrowed_root_and_source_do_not_match_another_root(self):
        entries = scanner.load_register(
            self.root, self.register([self.valid_entry(root="ic", source="path-patch")])
        )
        self.assertFalse(scanner.register_match(
            entries[0], {"ecosystem": "cargo", "name": "serde", "root": "sidecar", "source": "registry"}
        ))
        self.assertTrue(scanner.register_match(
            entries[0], {"ecosystem": "cargo", "name": "serde", "root": "ic", "source": "path-patch"}
        ))

    def test_pip_directives_are_not_dependencies(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = pathlib.Path(temporary.name)
        write(root, "web/requirements.txt", "-r requirements.txt\n\n# comment\nplaywright>=1.45,<2\n")
        write(root, "web/pyproject.toml", '[project]\nname = "w"\ndependencies = ["httpx>=0.27"]\n\n[project.optional-dependencies]\nvision = ["anthropic>=0.40"]\n')
        declarations = scanner.parse_requirements(root, "web/requirements.txt")
        self.assertEqual([item.name for item in declarations], ["playwright"])
        self.assertEqual(declarations[0].requirement, ">=1.45,<2")
        project = scanner.parse_pyproject(root, "web/pyproject.toml")
        self.assertEqual(
            sorted((item.name, item.kind) for item in project),
            [("anthropic", "optional"), ("httpx", "normal")],
        )
        self.assertEqual(len(scanner.PIP_DIRECTIVES.get("web/requirements.txt", [])), 1)

    def test_committed_register_loads(self):
        entries = scanner.load_register(ROOT)
        self.assertGreaterEqual(len(entries), 1)
        for entry in entries:
            self.assertTrue(entry["owner"])
            self.assertTrue(entry["work_item"])


class ReportAgeTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)

    def report(self, scanned_at):
        path = self.root / "report.json"
        path.write_text(json.dumps({"scanned_at": scanned_at}), encoding="utf-8")
        return path

    def test_fresh_report_passes(self):
        path = self.report("2027-01-01T00:00:00+00:00")
        self.assertEqual(scanner.check_report_age(path, 14, now="2027-01-05T00:00:00+00:00"), scanner.EXIT_OK)

    def test_stale_report_fails(self):
        path = self.report("2026-01-01T00:00:00+00:00")
        self.assertEqual(scanner.check_report_age(path, 14, now="2027-01-05T00:00:00+00:00"), scanner.EXIT_STALE)

    def test_unreadable_report_fails(self):
        path = self.root / "missing.json"
        self.assertEqual(scanner.check_report_age(path, 14), scanner.EXIT_INCOMPLETE)

    def test_report_without_timestamp_fails(self):
        path = self.root / "report.json"
        path.write_text(json.dumps({}), encoding="utf-8")
        self.assertEqual(scanner.check_report_age(path, 14), scanner.EXIT_INCOMPLETE)
