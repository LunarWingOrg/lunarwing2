#!/usr/bin/env python3
"""Validate a release tag against every versioned package the release ships.

Eleven packages carry the product version: the daemon, the five workspace
crates, the XMPP bridge and the four WASM channels. Each normally holds the
tag's ``major.minor.patch`` version exactly.

A package bumped for a change inside a release cycle can legitimately sit one
patch release ahead of the tag being cut: ``v2.2.3.0`` and ``v2.2.3.1`` shipped
the multica channel at ``2.2.4``. Such packages declare how far ahead they may
run in ``Manifest.patches_ahead``; anything further, or any other package
ahead, is drift the gate must catch.
"""

import argparse
import dataclasses
import os
import pathlib
import re
import sys
import tempfile
import tomllib
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[2]
TAG_PATTERN = re.compile(
    r"^v(?P<major>\d+)\.(?P<minor>\d+)\.(?P<patch>\d+)\.(?P<release>\d+)"
    r"(?:-rc(?P<rc>[1-9]\d*))?$"
)


@dataclasses.dataclass(frozen=True)
class Manifest:
    path: pathlib.Path
    patches_ahead: int = 0


MANIFESTS = [
    Manifest(pathlib.Path("ic/Cargo.toml")),
    Manifest(pathlib.Path("ic/crates/lunarwing_common/Cargo.toml")),
    Manifest(pathlib.Path("ic/crates/lunarwing_engine/Cargo.toml")),
    Manifest(pathlib.Path("ic/crates/lunarwing_health_metrics/Cargo.toml")),
    Manifest(pathlib.Path("ic/crates/lunarwing_safety/Cargo.toml")),
    Manifest(pathlib.Path("ic/crates/lunarwing_skills/Cargo.toml")),
    Manifest(pathlib.Path("ic/bridges/xmpp-bridge/Cargo.toml")),
    Manifest(pathlib.Path("ic/channels-src/xmpp/Cargo.toml")),
    Manifest(pathlib.Path("darkirc_channel_for_lunarwing/darkirc/Cargo.toml")),
    Manifest(pathlib.Path("lunarwing_weechat_wss/weechat_relay/Cargo.toml")),
    # Bumped mid-cycle for WI#1015, so v2.2.3.0/v2.2.3.1 shipped it at 2.2.4.
    Manifest(pathlib.Path("ic/channels-src/multica/Cargo.toml"), patches_ahead=1),
]


def bumped_version(version: str, patches: int) -> str:
    major, minor, patch = (int(part) for part in version.split("."))
    return f"{major}.{minor}.{patch + patches}"


def expected_versions(crate_version: str, patches_ahead: int) -> tuple[str, ...]:
    return tuple(
        bumped_version(crate_version, offset) for offset in range(patches_ahead + 1)
    )


def validate_release(tag: str, protected: bool, root: pathlib.Path) -> list[str]:
    errors: list[str] = []
    match = TAG_PATTERN.fullmatch(tag)
    if not match:
        return [f"unsupported release tag: {tag!r}"]
    if not protected:
        errors.append(f"release tag {tag} is not protected")

    parts = match.groupdict()
    release_version = ".".join(
        (parts["major"], parts["minor"], parts["patch"], parts["release"])
    )
    crate_version = ".".join((parts["major"], parts["minor"], parts["patch"]))

    for manifest in MANIFESTS:
        path = root / manifest.path
        if not path.is_file():
            errors.append(f"missing Cargo manifest: {manifest.path}")
            continue
        with path.open("rb") as stream:
            version = tomllib.load(stream).get("package", {}).get("version")
        expected = expected_versions(crate_version, manifest.patches_ahead)
        if version not in expected:
            errors.append(
                f"{manifest.path} has version {version!r}; expected "
                + " or ".join(repr(candidate) for candidate in expected)
            )

    notes = next(
        (
            candidate
            for candidate in (
                root / f"RELEASE-v{release_version}.md",
                root / "docs" / "releases" / f"RELEASE-v{release_version}.md",
            )
            if candidate.is_file()
        ),
        None,
    )
    if notes is None:
        errors.append(f"missing release notes: RELEASE-v{release_version}.md")
    else:
        content = notes.read_text(encoding="utf-8")
        if release_version not in content:
            errors.append(f"{notes.name} does not contain {release_version}")
        codename = next(
            (line for line in content.splitlines() if "codename" in line.lower()),
            "",
        )
        if not codename or "unknown" in codename.lower():
            errors.append(f"{notes.name} must name a non-UNKNOWN codename")

    return errors


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(ReleaseVersionTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    tag = os.environ.get("CI_COMMIT_TAG", "")
    protected = os.environ.get("CI_COMMIT_REF_PROTECTED") == "true"
    errors = validate_release(tag, protected, ROOT)

    if errors:
        print("\n".join(f"ERROR: {error}" for error in errors), file=sys.stderr)
        return 1

    print(
        f"Validated protected release tag {tag} against crate manifests and release notes."
    )
    return 0


class ReleaseVersionTests(unittest.TestCase):
    def write_manifest(
        self, root: pathlib.Path, manifest: Manifest, version: str
    ) -> None:
        path = root / manifest.path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(
            f'[package]\nname = "fixture"\nversion = "{version}"\n',
            encoding="utf-8",
        )

    def make_release_tree(
        self,
        root: pathlib.Path,
        crate_version: str = "2.0.1",
        codename: str = "Togishi",
        notes_dir: pathlib.Path | None = None,
    ) -> None:
        for manifest in MANIFESTS:
            self.write_manifest(root, manifest, crate_version)
        if notes_dir is None:
            notes_path = root / "RELEASE-v2.0.1.0.md"
        else:
            notes_path = root / "docs" / "releases" / "RELEASE-v2.0.1.0.md"
            notes_path.parent.mkdir(parents=True, exist_ok=True)
        notes_path.write_text(
            f"# LunarWing v2.0.1.0 - Codename `{codename}`\n",
            encoding="utf-8",
        )

    def find_manifest(self, path: str) -> Manifest:
        return next(
            manifest for manifest in MANIFESTS if str(manifest.path) == path
        )

    def test_release_notes_in_docs_releases_pass(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            self.make_release_tree(root, notes_dir=root)

            self.assertEqual(validate_release("v2.0.1.0", True, root), [])

    def test_missing_release_notes_fail(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            self.make_release_tree(root)
            (root / "RELEASE-v2.0.1.0.md").unlink()

            errors = validate_release("v2.0.1.0", True, root)

        self.assertTrue(any("missing release notes" in error for error in errors))

    def test_final_and_rc_tags_pass_complete_fixture(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            self.make_release_tree(root)

            self.assertEqual(validate_release("v2.0.1.0", True, root), [])
            self.assertEqual(validate_release("v2.0.1.0-rc1", True, root), [])

    def test_malformed_release_tags_fail(self) -> None:
        for tag in ("v2.0.1", "v2.0.1.0-rc0", "v2.0.1.0-rc01", "version-2"):
            with self.subTest(tag=tag):
                self.assertIn("unsupported release tag", validate_release(tag, True, ROOT)[0])

    def test_unprotected_tag_fails(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            self.make_release_tree(root)

            errors = validate_release("v2.0.1.0", False, root)

        self.assertIn("not protected", errors[0])

    def test_manifest_mismatch_and_unknown_codename_fail(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            self.make_release_tree(root, crate_version="2.0.0", codename="UNKNOWN")

            errors = validate_release("v2.0.1.0", True, root)

        self.assertTrue(any("expected '2.0.1'" in error for error in errors))
        self.assertTrue(any("non-UNKNOWN codename" in error for error in errors))

    def test_every_shipped_package_is_checked(self) -> None:
        expected = {
            "ic/Cargo.toml",
            "ic/crates/lunarwing_common/Cargo.toml",
            "ic/crates/lunarwing_engine/Cargo.toml",
            "ic/crates/lunarwing_health_metrics/Cargo.toml",
            "ic/crates/lunarwing_safety/Cargo.toml",
            "ic/crates/lunarwing_skills/Cargo.toml",
            "ic/bridges/xmpp-bridge/Cargo.toml",
            "ic/channels-src/xmpp/Cargo.toml",
            "darkirc_channel_for_lunarwing/darkirc/Cargo.toml",
            "lunarwing_weechat_wss/weechat_relay/Cargo.toml",
            "ic/channels-src/multica/Cargo.toml",
        }
        self.assertEqual({str(manifest.path) for manifest in MANIFESTS}, expected)

        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            self.make_release_tree(root)
            for path in sorted(expected):
                with self.subTest(manifest=path):
                    manifest = self.find_manifest(path)
                    self.write_manifest(root, manifest, "2.0.0")

                    errors = validate_release("v2.0.1.0", True, root)

                    self.assertTrue(
                        any(path in error and "2.0.0" in error for error in errors)
                    )
                    self.write_manifest(root, manifest, "2.0.1")

    def test_every_manifest_path_exists_in_the_repository(self) -> None:
        for manifest in MANIFESTS:
            with self.subTest(manifest=str(manifest.path)):
                self.assertTrue((ROOT / manifest.path).is_file())

    def test_multica_may_run_one_patch_ahead(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            self.make_release_tree(root)
            multica = self.find_manifest("ic/channels-src/multica/Cargo.toml")
            self.write_manifest(root, multica, "2.0.2")

            self.assertEqual(validate_release("v2.0.1.0", True, root), [])
            self.assertEqual(validate_release("v2.0.1.0-rc1", True, root), [])

    def test_multica_two_patches_ahead_fail(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            self.make_release_tree(root)
            multica = self.find_manifest("ic/channels-src/multica/Cargo.toml")
            self.write_manifest(root, multica, "2.0.3")

            errors = validate_release("v2.0.1.0", True, root)

        self.assertTrue(
            any(
                "ic/channels-src/multica/Cargo.toml" in error
                and "expected '2.0.1' or '2.0.2'" in error
                for error in errors
            )
        )

    def test_multica_behind_the_tag_fails(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            self.make_release_tree(root)
            multica = self.find_manifest("ic/channels-src/multica/Cargo.toml")
            self.write_manifest(root, multica, "2.0.0")

            errors = validate_release("v2.0.1.0", True, root)

        self.assertTrue(
            any(
                "ic/channels-src/multica/Cargo.toml" in error
                and "expected '2.0.1' or '2.0.2'" in error
                for error in errors
            )
        )

    def test_other_packages_may_not_run_ahead(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            self.make_release_tree(root)
            bridge = self.find_manifest("ic/bridges/xmpp-bridge/Cargo.toml")
            self.write_manifest(root, bridge, "2.0.2")

            errors = validate_release("v2.0.1.0", True, root)

        self.assertTrue(
            any(
                "ic/bridges/xmpp-bridge/Cargo.toml" in error
                and "expected '2.0.1'" in error
                for error in errors
            )
        )


if __name__ == "__main__":
    raise SystemExit(main())
