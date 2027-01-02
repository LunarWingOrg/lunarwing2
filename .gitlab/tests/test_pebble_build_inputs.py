#!/usr/bin/env python3
"""Regression checks for the Pebble lock-only input and its build guards."""

import copy
import hashlib
import importlib.util
import json
import os
import pathlib
import re
import shutil
import subprocess
import tempfile
import unittest
from unittest import mock

import yaml


ROOT = pathlib.Path(__file__).resolve().parents[2]


def load_module(name: str, path: pathlib.Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


config = load_module("validate_config", ROOT / ".gitlab/scripts/validate_config.py")
guard = load_module("verify_upstream_lock", ROOT / "pebble4lunarwing/scripts/verify_upstream_lock.py")

# WI#334: both proofs exercise the same commands. The operator probe takes
# the selected Dockerfile's Go version as a shell argument (WI#1346).
TOOLCHAIN_PROBE = r'''set -e; go_smoke=$(mktemp -d); trap "rm -rf ${go_smoke}" EXIT; export HOME="${go_smoke}"; command -v cargo; command -v rustc; command -v go; command -v rustup; cargo --version; rustc --version; go version; rustup --version; [ "$(GOTOOLCHAIN=local go version)" = "go version go1.27.5 linux/$(dpkg --print-architecture)" ]; printf "package main\n\nimport \"fmt\"\n\nfunc main() { fmt.Println(\"lunarwing go smoke ok\") }\n" > "${go_smoke}/main.go"; cd "${go_smoke}"; GOTOOLCHAIN=local GOPROXY=off GOCACHE="${go_smoke}/cache" GOPATH="${go_smoke}/gopath" go run main.go'''


def pinned_go_version(dockerfile_text: str) -> str:
    """WI#1346: the single Go archive version a worker Dockerfile installs."""
    versions = set(re.findall(r"go\.dev/dl/go([0-9][0-9.]*)\.linux-", dockerfile_text))
    if len(versions) != 1:
        raise AssertionError(f"expected exactly one pinned Go archive version, found {sorted(versions)}")
    return versions.pop()


class WorkerSshCapabilityTests(unittest.TestCase):
    def test_pebble_installs_and_smoke_checks_ssh(self):
        dockerfile = (ROOT / "pebble4lunarwing/Dockerfile").read_text(encoding="utf-8")
        self.assertIn(
            "ca-certificates git curl procps tini openssh-client; \\\n"
            "    command -v ssh >/dev/null;",
            dockerfile,
        )
        smoke = (ROOT / "pebble4lunarwing/scripts/smoke-task-shell-toolchain.sh").read_text(encoding="utf-8")
        self.assertIn("ssh_probe='set -e; command -v ssh'", smoke)
        self.assertIn('exec "${name}" /bin/sh -lc "${ssh_probe}"', smoke)


class LockDeltaTests(unittest.TestCase):
    def setUp(self):
        self.upstream = {
            "version": 4,
            "package": [
                {"name": "rustls", "version": "0.23.41", "source": "registry+example", "checksum": "tls-old"},
                {"name": "rustls-webpki", "version": "0.103.13", "source": "registry+example", "checksum": "webpki-old"},
                {"name": "unrelated", "version": "1.0.0", "source": "registry+example", "checksum": "original", "dependencies": ["rustls"]},
                {"name": "unrelated", "version": "2.0.0", "source": "registry+example", "checksum": "second-version"},
            ],
        }
        self.patched = copy.deepcopy(self.upstream)
        self.patched["package"][0].update(version="0.23.45", checksum="tls-new")
        self.patched["package"][1].update(version="0.103.15", checksum="webpki-new")
        # The real override also retires upstream's yanked chacha20 0.10.1 pin.
        for records in (self.upstream, self.patched):
            records["package"].append(
                {"name": "chacha20", "version": "0.10.1", "source": "registry+example", "checksum": "chacha-yanked"}
            )
        self.patched["package"][-1].update(version="0.10.2", checksum="chacha-new")

    def test_intended_tls_patch(self):
        guard.check_package_delta(self.upstream, self.patched)

    def test_noop_override_rejected(self):
        # Once upstream ships its own fixed lock the override becomes a no-op;
        # the guard must fail loudly so the stale input cannot linger.
        with self.assertRaisesRegex(ValueError, "no-op"):
            guard.check_package_delta(self.upstream, copy.deepcopy(self.upstream))

    def test_earlier_version_record_edit_rejected(self):
        # Multi-version crates (cpufeatures, getrandom, …) must be keyed by
        # (name, version, source): editing or dropping only an earlier record
        # of an allowlisted-name crate still fails the complete-record check.
        patched = copy.deepcopy(self.patched)
        for package in patched["package"]:
            if package["name"] == "unrelated" and package["version"] == "1.0.0":
                package["checksum"] = "tampered-earlier-record"
        with self.assertRaisesRegex(ValueError, "outside allowlist.*unrelated"):
            guard.check_package_delta(self.upstream, patched)

    def test_unrelated_record_fields(self):
        for field, value in (
            ("version", "1.0.1"), ("source", "registry+other"),
            ("checksum", "tampered"), ("dependencies", ["rustls", "new-dependency"]),
            ("replace", "another-package"),
        ):
            with self.subTest(field=field):
                patched = copy.deepcopy(self.patched)
                patched["package"][2][field] = value
                with self.assertRaisesRegex(ValueError, "outside allowlist.*unrelated"):
                    guard.check_package_delta(self.upstream, patched)

    def test_package_addition_and_removal(self):
        for add in (True, False):
            with self.subTest(add=add):
                patched = copy.deepcopy(self.patched)
                if add:
                    patched["package"].append({"name": "injected", "version": "1.0.0"})
                else:
                    patched["package"].pop(2)  # drop the "unrelated" 1.0.0 record
                with self.assertRaisesRegex(ValueError, "outside allowlist"):
                    guard.check_package_delta(self.upstream, patched)

    def test_duplicate_package_identity_rejected(self):
        self.patched["package"].append(copy.deepcopy(self.patched["package"][2]))
        with self.assertRaisesRegex(ValueError, "duplicate"):
            guard.check_package_delta(self.upstream, self.patched)

    def test_lock_metadata_change_rejected(self):
        self.patched["version"] = 3
        with self.assertRaisesRegex(ValueError, "metadata changed"):
            guard.check_package_delta(self.upstream, self.patched)

    def test_package_order_is_irrelevant(self):
        self.patched["package"].reverse()
        guard.check_package_delta(self.upstream, self.patched)

    def test_digest_gate_and_toml_parsing(self):
        with tempfile.TemporaryDirectory() as temporary:
            upstream = pathlib.Path(temporary) / "upstream.lock"
            patched = pathlib.Path(temporary) / "patched.lock"
            text = 'version = 4\n[[package]]\nname = "rustls"\nversion = "0.23.41"\n'
            upstream.write_text(text, encoding="utf-8")
            patched.write_text(text.replace("0.23.41", "0.23.45"), encoding="utf-8")
            digest = hashlib.sha256(patched.read_bytes()).hexdigest()
            guard.verify(upstream, patched, digest)
            for invalid in ("", "0" * 64):
                with self.subTest(digest=invalid), self.assertRaises(ValueError):
                    guard.verify(upstream, patched, invalid)
            patched.write_text("not valid TOML", encoding="utf-8")
            digest = hashlib.sha256(patched.read_bytes()).hexdigest()
            with self.assertRaises(ValueError):
                guard.verify(upstream, patched, digest)

    def test_dockerfile_has_reviewed_default_and_uses_guard(self):
        dockerfile = (ROOT / "pebble4lunarwing/Dockerfile").read_text(encoding="utf-8")
        digest = config.extract_arg_default(dockerfile, "PEBBLE_LOCK_SHA256")
        self.assertEqual(digest, hashlib.sha256((ROOT / "pebble4lunarwing/upstream/Cargo.lock").read_bytes()).hexdigest())
        self.assertIn('RUN python3 /tmp/verify-pebble-lock.py pebble/Cargo.lock', dockerfile)
        self.assertIn('"${PEBBLE_LOCK_SHA256}"', dockerfile)
        self.assertIn("git python3", dockerfile)
        build_script = (ROOT / ".gitlab/scripts/build-worker-image.sh").read_text(encoding="utf-8")
        self.assertIn("pebble4lunarwing/scripts/verify_upstream_lock.py\n", build_script)
        self.assertNotIn("PEBBLE_LOCK_SHA256=", build_script)  # CI uses the reviewed default too.

    def test_request_events_patch_is_a_checked_build_input(self):
        patch = "pebble4lunarwing/patches/wi477-request-events.patch"
        self.assertTrue((ROOT / patch).is_file())
        dockerfile = (ROOT / "pebble4lunarwing/Dockerfile").read_text(encoding="utf-8")
        self.assertIn(f"COPY {patch} /tmp/wi477-request-events.patch", dockerfile)
        self.assertIn("git -C /build/pebble apply --check /tmp/wi477-request-events.patch", dockerfile)
        self.assertIn("git -C /build/pebble apply /tmp/wi477-request-events.patch", dockerfile)
        build_script = (ROOT / ".gitlab/scripts/build-worker-image.sh").read_text(encoding="utf-8")
        self.assertIn(f"{patch}\n", build_script)

    def test_wi1327_tool_result_merge_patch_is_a_checked_build_input(self):
        # WI#1327: parallel tool calls convert into consecutive user messages
        # that nano-gpt rejects with "missing tool_result blocks"; the patch
        # must be a checked build input like the WI#477 request-event patch.
        patch = "pebble4lunarwing/patches/wi1327-merge-tool-results.patch"
        self.assertTrue((ROOT / patch).is_file())
        dockerfile = (ROOT / "pebble4lunarwing/Dockerfile").read_text(encoding="utf-8")
        self.assertIn(f"COPY {patch} /tmp/wi1327-merge-tool-results.patch", dockerfile)
        self.assertIn(
            "git -C /build/pebble apply --check /tmp/wi1327-merge-tool-results.patch",
            dockerfile,
        )
        self.assertIn(
            "git -C /build/pebble apply /tmp/wi1327-merge-tool-results.patch",
            dockerfile,
        )
        build_script = (ROOT / ".gitlab/scripts/build-worker-image.sh").read_text(encoding="utf-8")
        self.assertIn(f"{patch}\n", build_script)
        # The patch is applied after the WI#477 patch it builds on. Compare
        # the apply commands themselves (BNQ-2), not the first filename
        # mention, so swapping the two RUN steps fails even when the COPY
        # lines stay in order.
        self._assert_patch_apply_order(dockerfile)
        # BNQ-2: the release build runs the focused converter tests and a
        # zero-match filter fails the image build.
        self.assertIn(
            "cargo test --release --locked --bin pebble convert_messages_",
            dockerfile,
        )
        self.assertIn("grep -Eq 'test result: ok\\. [1-9][0-9]* passed'", dockerfile)

    def _assert_patch_apply_order(self, dockerfile: str) -> None:
        commands = (
            "git -C /build/pebble apply --check /tmp/wi477-request-events.patch",
            "git -C /build/pebble apply /tmp/wi477-request-events.patch",
            "git -C /build/pebble apply --check /tmp/wi1327-merge-tool-results.patch",
            "git -C /build/pebble apply /tmp/wi1327-merge-tool-results.patch",
        )
        positions = []
        for command in commands:
            self.assertIn(command, dockerfile)
            positions.append(dockerfile.index(command))
        self.assertEqual(positions, sorted(positions))

    def test_wi1327_patch_order_guard_rejects_swapped_apply_steps(self):
        # BNQ-2 control: swapping only the two apply commands (COPY order
        # unchanged) slipped past the old first-filename check; the
        # command-order guard must reject that swap.
        dockerfile = (ROOT / "pebble4lunarwing/Dockerfile").read_text(encoding="utf-8")
        self._assert_patch_apply_order(dockerfile)
        swapped = dockerfile.replace(
            "git -C /build/pebble apply /tmp/wi477-request-events.patch",
            "@@wi477-apply@@",
        ).replace(
            "git -C /build/pebble apply /tmp/wi1327-merge-tool-results.patch",
            "git -C /build/pebble apply /tmp/wi477-request-events.patch",
        ).replace(
            "@@wi477-apply@@",
            "git -C /build/pebble apply /tmp/wi1327-merge-tool-results.patch",
        )
        self.assertNotEqual(swapped, dockerfile)
        with self.assertRaises(AssertionError):
            self._assert_patch_apply_order(swapped)

    def test_matching_digest_does_not_authorize_package_addition(self):
        with tempfile.TemporaryDirectory() as temporary:
            upstream = pathlib.Path(temporary) / "upstream.lock"
            patched = pathlib.Path(temporary) / "patched.lock"
            text = 'version = 4\n[[package]]\nname = "rustls"\nversion = "0.23.41"\n'
            upstream.write_text(text, encoding="utf-8")
            patched.write_text(text + '\n[[package]]\nname = "injected"\nversion = "1.0.0"\n', encoding="utf-8")
            digest = hashlib.sha256(patched.read_bytes()).hexdigest()
            with self.assertRaisesRegex(ValueError, "outside allowlist.*injected"):
                guard.verify(upstream, patched, digest)

    def test_both_compose_services_use_the_canonical_dockerfile_default(self):
        compose = yaml.safe_load((ROOT / "pebble4lunarwing/docker-compose.yml").read_text(encoding="utf-8"))
        for name in ("pebble-worker", "pebble-cli"):
            with self.subTest(service=name):
                build = compose["services"][name]["build"]
                self.assertEqual(build["context"], "..")
                self.assertEqual(build["dockerfile"], "pebble4lunarwing/Dockerfile")
                self.assertNotIn("PEBBLE_LOCK_SHA256", build.get("args", {}))


class TaskShellToolchainPathTests(unittest.TestCase):
    """WI#334: the pebble task shell must keep cargo/go on PATH across the
    /etc/profile login reset in upstream's `/bin/sh -lc` spawn."""

    def setUp(self):
        self.dockerfile = (ROOT / "pebble4lunarwing/Dockerfile").read_text(encoding="utf-8")

    def test_dockerfile_installs_reset_proof_toolchain_anchors(self):
        # Login shells: /etc/profile.d snippet restores the toolchain env.
        self.assertIn(
            "COPY pebble4lunarwing/scripts/toolchain-profile.sh /etc/profile.d/lunarwing-toolchain.sh",
            self.dockerfile,
        )
        # Sanitised shells: real-binary symlinks under /usr/local/bin and a
        # rustup wrapper that re-exports RUSTUP_HOME/CARGO_HOME.
        for line in (
            'ln -s "${toolchain_bins}/cargo" /usr/local/bin/cargo',
            'ln -s "${toolchain_bins}/rustc" /usr/local/bin/rustc',
            'ln -s /usr/local/go/bin/go /usr/local/bin/go',
            "install -m 0755 /usr/local/share/lunarwing/rustup-wrapper.sh /usr/local/bin/rustup",
        ):
            with self.subTest(line=line):
                self.assertIn(line, self.dockerfile)
        # Build-time proof: pebble's real spawn mode (/bin/sh -lc with the
        # image env) plus a fully sanitised leg — never the old bash probe.
        self.assertNotIn("env -i bash -lc", self.dockerfile)
        self.assertIn(f"/bin/sh -lc '{TOOLCHAIN_PROBE}'", self.dockerfile)
        self.assertIn(f"env -i /bin/sh -c '{TOOLCHAIN_PROBE}'", self.dockerfile)

    def test_anchor_scripts_exist_with_expected_content(self):
        profile = (ROOT / "pebble4lunarwing/scripts/toolchain-profile.sh").read_text(encoding="utf-8")
        # Needles are the functional lines, not the header comment, so
        # deleting every export/PATH edit fails the test. PATH entries are
        # prepended in reverse priority order through a guard helper that
        # rejects relative/empty homes and never adds an empty PATH entry.
        for needle in (
            'export RUSTUP_HOME="${RUSTUP_HOME:-/usr/local/rustup}"',
            'export CARGO_HOME="${CARGO_HOME:-/usr/local/cargo}"',
            'export GOROOT="${GOROOT:-/usr/local/go}"',
            'export GOPATH="${GOPATH:-/root/go}"',
            '_lw_tc_prepend "${GOPATH}/bin"',  # `go install`ed tools survive the login reset
            '_lw_tc_prepend "${GOROOT}/bin"',
            '_lw_tc_prepend "${CARGO_HOME}/bin"',  # last prepend sorts first: rustup proxies ahead of the /usr/local/bin symlinks
            '[ -d "$1" ] || return 0',
            'PATH="$1:${PATH}"',
            "unset -f _lw_tc_prepend",
        ):
            with self.subTest(needle=needle):
                self.assertIn(needle, profile)
        wrapper = (ROOT / "pebble4lunarwing/scripts/rustup-wrapper.sh").read_text(encoding="utf-8")
        for needle in (
            'export RUSTUP_HOME="${RUSTUP_HOME:-/usr/local/rustup}"',
            'export CARGO_HOME="${CARGO_HOME:-/usr/local/cargo}"',
            'exec /usr/local/cargo/bin/rustup "$@"',
        ):
            with self.subTest(needle=needle):
                self.assertIn(needle, wrapper)
        smoke = (ROOT / "pebble4lunarwing/scripts/smoke-task-shell-toolchain.sh").read_text(encoding="utf-8")
        # Both legs probe the shared command set: pebble's real spawn mode
        # (/bin/sh -lc, image env) and a fully sanitised shell. The runtime
        # honours CONTAINER_RT before autodetecting and never pulls.
        version = pinned_go_version(self.dockerfile)
        runtime_probe = TOOLCHAIN_PROBE.replace(f"go{version} linux/", "go${1} linux/")
        for needle in (
            f"probe='{runtime_probe}'",
            'runtime="${CONTAINER_RT}"',
            'run --rm --pull=never --network=none --entrypoint /bin/sh "${ref}" -lc "${probe}" sh "$go_version"',
            'run --rm --pull=never --network=none --entrypoint env "${ref}" -i /bin/sh -c "${probe}" sh "$go_version"',
            'exec "${name}" /bin/sh -lc "${probe}" sh "$go_version"',
            'exec "${name}" env -i /bin/sh -c "${probe}" sh "$go_version"',
        ):
            with self.subTest(needle=needle):
                self.assertIn(needle, smoke)

    def test_every_pebble_build_smokes_the_candidate_before_promotion(self):
        build_lib = (ROOT / "ic/scripts/mt-admin-lib/05-tenant-build.sh").read_text(encoding="utf-8")
        pebble_build = build_lib.split("build_pebble_worker() {", 1)[1].split("\n}", 1)[0]
        self.assertIn('output_tag="$(worker_image_ref pebble)"', pebble_build)
        self.assertIn('build_tag="${output_tag}-candidate-$$"', pebble_build)
        ssh_probe = pebble_build.index('CONTAINER_RT="$CONTAINER_RT" "$smoke_script" ssh "$build_tag"')
        fat_probe = pebble_build.index('CONTAINER_RT="$CONTAINER_RT" "$smoke_script" image "$build_tag"')
        promote = pebble_build.index('"$CONTAINER_RT" tag "$build_tag" "$output_tag"')
        self.assertLess(ssh_probe, fat_probe)
        self.assertLess(fat_probe, promote)

    def test_smoke_helper_resolves_from_mt_admin(self):
        build_lib = (ROOT / "ic/scripts/mt-admin-lib/05-tenant-build.sh").read_text(encoding="utf-8")
        # WI#1089: the smoke helper is an operator-side tool, so its default
        # resolves from mt-admin's own location rather than from
        # LUNARWING_ROOT, which callers legitimately point at a tenant source
        # root that carries no pebble4lunarwing/scripts.
        self.assertIn('smoke_lib_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"', build_lib)
        self.assertIn('local smoke_script="${LUNARWING_PEBBLE_TOOLCHAIN_SMOKE:-$smoke_lib_dir/../../../pebble4lunarwing/scripts/smoke-task-shell-toolchain.sh}"', build_lib)
        self.assertNotIn('LUNARWING_PEBBLE_TOOLCHAIN_SMOKE:-$LUNARWING_ROOT/', build_lib)

    def test_ci_image_build_tracks_the_new_inputs(self):
        build_script = (ROOT / ".gitlab/scripts/build-worker-image.sh").read_text(encoding="utf-8")
        for path in ("pebble4lunarwing/scripts/toolchain-profile.sh", "pebble4lunarwing/scripts/rustup-wrapper.sh"):
            with self.subTest(path=path):
                self.assertIn(path, build_script)

    def test_ci_image_build_tracks_the_self_update_guard(self):
        # WI#425: the self-update refusal wrapper is a build-executed input
        # (installed over /usr/local/bin/pebble), so it hashes into the
        # worker-inputs manifest like the opencode2 wrapper does (CY-4).
        build_script = (ROOT / ".gitlab/scripts/build-worker-image.sh").read_text(encoding="utf-8")
        self.assertIn("pebble4lunarwing/scripts/pebble-self-update-guard.sh", build_script)

        dockerfile = (ROOT / "pebble4lunarwing/Dockerfile").read_text(encoding="utf-8")
        self.assertIn("COPY --from=builder /build/pebble/target/release/pebble /usr/local/lib/pebble/pebble", dockerfile)
        self.assertIn("COPY pebble4lunarwing/scripts/pebble-self-update-guard.sh /usr/local/bin/pebble", dockerfile)


class WorkerSourceProvenanceTests(unittest.TestCase):
    def test_every_tenant_lane_uses_the_operator_archive(self):
        build_lib = (ROOT / "ic/scripts/mt-admin-lib/05-tenant-build.sh").read_text(encoding="utf-8")
        for lane in ("pebble4lunarwing", "opencode4lunarwing", "opencode2.4lunarwing", "kimicode4lunarwing"):
            with self.subTest(lane=lane):
                self.assertIn(f'_prepare_worker_build_source "$source_root" {lane} "$release_ref"', build_lib)
        for needle in (
            'git -C "$LUNARWING_ROOT" cat-file -e "${revision}^{commit}"',
            'git -C "$LUNARWING_ROOT" merge-base --is-ancestor "$revision" "$release_ref"',
            'git -C "$LUNARWING_ROOT" archive --format=tar --output="$archive"',
            'worker source archive contains a link or special file',
        ):
            with self.subTest(needle=needle):
                self.assertIn(needle, build_lib)

    def test_default_release_ref_is_operator_controlled(self):
        build_lib = (ROOT / "ic/scripts/mt-admin-lib/05-tenant-build.sh").read_text(encoding="utf-8")
        self.assertIn('requested="$(_default_operator_worker_release_ref)"', build_lib)
        self.assertIn('git -C "$LUNARWING_ROOT" symbolic-ref --quiet HEAD', build_lib)
        self.assertIn('git -C "$LUNARWING_ROOT" rev-parse --verify HEAD', build_lib)
        self.assertNotIn('_worker_source_git "$source_root" symbolic-ref', build_lib)
        self.assertGreaterEqual(build_lib.count('[[ "$BASHPID" == "$$"'), 3)

    def test_upgrade_paths_forward_operator_target_and_selected_commit(self):
        lifecycle = (ROOT / "ic/scripts/mt-admin-lib/04-tenant-lifecycle.sh").read_text(encoding="utf-8")
        wrapper = (ROOT / "ic/scripts/upgrade-tenant.sh").read_text(encoding="utf-8")
        dispatcher = (ROOT / "ic/scripts/lunarwing-mt-admin.sh").read_text(encoding="utf-8")
        self.assertIn('_resolve_operator_upgrade_target "$target"', lifecycle)
        self.assertIn(
            '"${upgrade_workers[opencode2]}" "$operator_release_ref" "${upgrade_workers[lunardepth]}" '
            '"$sandbox_policy" "$target_commit"',
            lifecycle,
        )
        self.assertIn('TARGET_COMMIT="$(mt resolve-upgrade-target "$TARGET_REF")"', wrapper)
        self.assertIn(
            'cand_args=(build-worker-candidates "$TENANT" --enabled --target "$TARGET_REF" '
            '--selected-commit "$TARGET_COMMIT" --sandbox-image "$SANDBOX_IMAGE_POLICY")',
            wrapper,
        )
        self.assertNotIn("git -C \"$LWROOT\" rev-parse --verify 'HEAD^{commit}'", wrapper)
        self.assertIn('export LUNARWING_MT_UPGRADE_RELEASE_REF="$TARGET_REF"', wrapper)
        self.assertIn('export LUNARWING_MT_UPGRADE_SELECTED_COMMIT="$TARGET_COMMIT"', wrapper)
        self.assertIn('run mt report-sandbox-image "$TENANT"', wrapper)
        self.assertIn('"${cand_workers[pebble]}" false "$cand_target"', dispatcher)
        self.assertIn('"$cand_sandbox_policy" "$cand_selected_commit"', dispatcher)


class ToolchainProfileBehaviourTests(unittest.TestCase):
    """WI#334: source toolchain-profile.sh in a real POSIX shell and assert
    the resulting PATH, instead of only string-matching the script."""

    PROFILE = ROOT / "pebble4lunarwing/scripts/toolchain-profile.sh"
    SCRIPTS = (
        ROOT / "pebble4lunarwing/scripts/toolchain-profile.sh",
        ROOT / "pebble4lunarwing/scripts/rustup-wrapper.sh",
        ROOT / "pebble4lunarwing/scripts/smoke-task-shell-toolchain.sh",
    )

    def source_profile(self, env, sources=1, shell="sh"):
        snippet = "".join(f'. "{self.PROFILE}"; ' for _ in range(sources))
        cmd = snippet + 'printf "%s\\n" "$PATH"; printf "%s %s %s %s\\n" "$RUSTUP_HOME" "$CARGO_HOME" "$GOROOT" "$GOPATH"'
        # Resolve the shell to an absolute path: some tests deliberately run
        # with an empty/gutted PATH, which would break the exec lookup.
        shell_bin = shutil.which(shell) or shell
        result = subprocess.run([shell_bin, "-c", cmd], env=env, capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 0, f"{shell}: {result.stderr}")
        lines = result.stdout.splitlines()
        self.assertEqual(len(lines), 2, result.stdout)
        return lines[0].split(":"), lines[1]

    def fat_env(self, base):
        for name in ("cargo", "go", "gopath"):
            (base / name / "bin").mkdir(parents=True)
        return {
            # The post-/etc/profile PATH shape: toolchain entries already gone.
            "PATH": "/usr/local/sbin:/usr/local/bin:/usr/bin:/bin",
            "HOME": str(base),
            "CARGO_HOME": str(base / "cargo"),
            "GOROOT": str(base / "go"),
            "GOPATH": str(base / "gopath"),
        }

    def assert_fat_behaviour(self, shell):
        with tempfile.TemporaryDirectory() as tmp:
            base = pathlib.Path(tmp)
            path, _homes = self.source_profile(self.fat_env(base), shell=shell)
        cargo_bin = str(base / "cargo" / "bin")
        # The image ENV PATH order is restored ahead of the reset PATH:
        # rustup proxies first (ahead of the /usr/local/bin real-binary
        # symlinks, so rust-toolchain.toml keeps working), then GOROOT/bin,
        # then GOPATH/bin for `go install`ed tools.
        self.assertEqual(
            path[:3],
            [cargo_bin, str(base / "go" / "bin"), str(base / "gopath" / "bin")],
        )
        self.assertEqual(path[3:], ["/usr/local/sbin", "/usr/local/bin", "/usr/bin", "/bin"])

    def test_fat_image_path_ordering(self):
        self.assert_fat_behaviour("sh")

    @unittest.skipUnless(shutil.which("dash"), "dash not installed on this host")
    def test_fat_image_path_ordering_under_dash(self):
        # dash is the image's /bin/sh and the strictest POSIX reader.
        self.assert_fat_behaviour("dash")

    def test_sourcing_twice_adds_no_duplicates(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = pathlib.Path(tmp)
            path, _homes = self.source_profile(self.fat_env(base), sources=2)
        self.assertEqual(len(path), len(set(path)), path)

    def test_slim_image_is_inert(self):
        env = {"PATH": "/usr/local/bin:/usr/bin:/bin", "HOME": "/root"}
        path, homes = self.source_profile(env)
        self.assertEqual(":".join(path), "/usr/local/bin:/usr/bin:/bin")
        # Toolchain homes are still defaulted for downstream readers, but no
        # PATH entry appears for the missing directories.
        self.assertEqual(homes, "/usr/local/rustup /usr/local/cargo /usr/local/go /root/go")

    def test_relative_or_empty_homes_never_reach_path(self):
        # DV-7: a relative home must not become a relative PATH entry (it
        # would resolve against the caller's current directory).
        env = {
            "PATH": "/usr/local/bin:/usr/bin:/bin",
            "HOME": "/root",
            "CARGO_HOME": ".",
            "GOROOT": "relative/go",
            "GOPATH": "",
        }
        path, _homes = self.source_profile(env)
        self.assertEqual(":".join(path), "/usr/local/bin:/usr/bin:/bin")

    def test_empty_path_gains_no_empty_entry(self):
        # DV-7: prepending to an empty PATH must not leave a trailing colon
        # (an empty PATH entry means the current directory).
        with tempfile.TemporaryDirectory() as tmp:
            base = pathlib.Path(tmp)
            (base / "cargo" / "bin").mkdir(parents=True)
            env = {
                "PATH": "",
                "HOME": str(base),
                "CARGO_HOME": str(base / "cargo"),
                "GOROOT": str(base / "go"),
                "GOPATH": str(base / "gopath"),
            }
            path, _homes = self.source_profile(env)
        self.assertEqual(path, [str(base / "cargo" / "bin")])

    def test_scripts_pass_sh_syntax_check(self):
        for script in self.SCRIPTS:
            with self.subTest(script=script.name):
                result = subprocess.run(["sh", "-n", str(script)], capture_output=True, text=True, check=False)
                self.assertEqual(result.returncode, 0, result.stderr)

    @unittest.skipUnless(shutil.which("dash"), "dash not installed on this host")
    def test_scripts_pass_dash_syntax_check(self):
        # dash aborts the whole task command on a profile.d syntax error, so
        # the snippet must parse under dash, not only under bash-as-sh.
        for script in self.SCRIPTS:
            with self.subTest(script=script.name):
                result = subprocess.run(["dash", "-n", str(script)], capture_output=True, text=True, check=False)
                self.assertEqual(result.returncode, 0, result.stderr)


class SmokeScriptStubRuntimeTests(unittest.TestCase):
    """WI#334 (DV-4): run the real smoke script against stub container
    runtimes and assert argv, exit-code propagation, and runtime choice."""

    SMOKE = ROOT / "pebble4lunarwing/scripts/smoke-task-shell-toolchain.sh"

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.bin = pathlib.Path(temporary.name)
        self.log = self.bin / "argv.log"
        self.fail_marker = self.bin / "fail.marker"
        for name in ("podman", "docker"):
            stub = self.bin / name
            stub.write_text(
                "#!/bin/sh\n"
                'name="$(basename "$0")"\n'
                'printf "%s" "$name" >> "$STUB_LOG"\n'
                'for arg in "$@"; do printf " %s" "$arg" >> "$STUB_LOG"; done\n'
                'printf "\\n" >> "$STUB_LOG"\n'
                '[ ! -f "$STUB_FAIL" ] || { echo "stub $name failure" >&2; exit 1; }\n'
                'echo "stub $name ran"\n',
                encoding="utf-8",
            )
            stub.chmod(0o755)

    def run_smoke(self, *args, **env_overrides):
        env = {
            "PATH": f"{self.bin}:/usr/local/bin:/usr/bin:/bin",
            "STUB_LOG": str(self.log),
            "STUB_FAIL": str(self.fail_marker),
        }
        env.update(env_overrides)
        return subprocess.run(
            ["sh", str(self.SMOKE), *args],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )

    def log_lines(self):
        return self.log.read_text(encoding="utf-8").splitlines()

    def test_argv_and_success(self):
        result = self.run_smoke("image", "example.invalid/pebble:test")
        self.assertEqual(result.returncode, 0, result.stderr)
        lines = self.log_lines()
        self.assertEqual(len(lines), 2, lines)
        version = pinned_go_version((ROOT / "pebble4lunarwing/Dockerfile").read_text(encoding="utf-8"))
        for line in lines:
            with self.subTest(line=line):
                # Autodetect prefers podman; both legs are offline and must
                # never fall back to a registry pull (DV-1).
                self.assertTrue(line.startswith("podman run --rm --pull=never --network=none --entrypoint "))
                self.assertIn("example.invalid/pebble:test", line)
                self.assertTrue(line.endswith(f" sh {version}"))
        self.assertIn("smoke: PASS", result.stdout)

    def test_container_recheck_passes_the_selected_pin_to_both_shells(self):
        result = self.run_smoke("container", "older-pebble", "1.24.3")
        self.assertEqual(result.returncode, 0, result.stderr)
        ssh, login, clean = self.log_lines()
        self.assertTrue(ssh.endswith("command -v ssh"))
        for line in (login, clean):
            self.assertTrue(line.endswith(" sh 1.24.3"), line)

    def test_ssh_mode_is_a_single_offline_image_probe(self):
        result = self.run_smoke("ssh", "example.invalid/pebble:test")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            self.log_lines(),
            [
                "podman run --rm --pull=never --network=none --entrypoint /bin/sh "
                "example.invalid/pebble:test -lc set -e; command -v ssh"
            ],
        )

    def test_container_rt_overrides_autodetect(self):
        # DV-1: mt-admin passes the build runtime through; the smoke must not
        # probe a different store than the one the build wrote to.
        result = self.run_smoke("image", "ref", CONTAINER_RT="docker")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(all(line.startswith("docker ") for line in self.log_lines()))

    def test_unknown_container_rt_is_rejected(self):
        result = self.run_smoke("image", "ref", CONTAINER_RT="no-such-runtime")
        self.assertEqual(result.returncode, 2)
        self.assertIn("CONTAINER_RT", result.stderr)

    def test_failing_runtime_fails_the_smoke(self):
        # DV-4: pins run_leg's failure propagation (a `run_leg` that never
        # fails must fail this test).
        self.fail_marker.touch()
        result = self.run_smoke("image", "ref")
        self.assertEqual(result.returncode, 1)
        self.assertIn("smoke: FAIL", result.stderr)
        # run_leg aborts on the first failed leg; the second never runs.
        self.assertEqual(len(self.log_lines()), 1)


def extract_anchor_run_block(dockerfile: str) -> str:
    """Extract the WI#334 anchors RUN block (the one with the build-time
    proof) from the Dockerfile as an executable shell script."""
    marker = "# Build-time proof, two legs"
    start = dockerfile.index(marker)
    run_start = dockerfile.index("\nRUN ", start) + 1
    lines = []
    for line in dockerfile[run_start:].splitlines():
        stripped = line.strip()
        if stripped == "fi":
            lines.append("fi")
            break
        lines.append(stripped[:-1].rstrip() if stripped.endswith("\\") else stripped)
    else:
        raise AssertionError("anchors RUN block never closes")
    script = "\n".join(lines)
    if not script.startswith("RUN if [ "):
        raise AssertionError(f"unexpected anchors block start: {script[:80]}")
    return script[4:] + "\n"


@unittest.skipUnless(shutil.which("dash"), "dash not installed on this host")
class DockerfileAnchorRunBlockTests(unittest.TestCase):
    """WI#334 (DV-4/DV-5): execute the extracted anchors RUN block verbatim
    under dash against a stub toolchain tree at the real absolute paths — the
    same shape the fat image build runs. This needs root in a pristine
    Debian container (the ci-config image), so the fat-image proof executes
    in CI even though no lane builds the fat image."""

    MANAGED_DIRS = (
        "/usr/local/rustup",
        "/usr/local/cargo",
        "/usr/local/go",
        "/root/go",
    )
    MANAGED_LINKS = tuple(f"/usr/local/bin/{name}" for name in ("cargo", "rustc", "go", "gofmt", "rustup"))
    WRAPPER_SHARE = "/usr/local/share/lunarwing/rustup-wrapper.sh"
    PROFILE_D = "/etc/profile.d/lunarwing-toolchain.sh"

    def setUp(self):
        if not hasattr(os, "geteuid") or os.geteuid() != 0:
            self.skipTest("needs root to populate the absolute stub tree")
        if "dash" not in os.path.realpath("/bin/sh"):
            self.skipTest("the image /bin/sh is dash; this host's differs")
        if not os.path.isfile("/etc/profile") or not os.path.isdir("/etc/profile.d"):
            self.skipTest("needs a Debian-style /etc/profile + profile.d")
        for path in (*self.MANAGED_DIRS, *self.MANAGED_LINKS, self.WRAPPER_SHARE, self.PROFILE_D):
            if os.path.lexists(path):
                self.skipTest(f"{path} already exists; refusing to touch a real install")

    def tearDown(self):
        for link in self.MANAGED_LINKS:
            if os.path.lexists(link):
                os.unlink(link)
        for path in (self.PROFILE_D, self.WRAPPER_SHARE):
            if os.path.lexists(path):
                os.unlink(path)
        share_dir = pathlib.Path(self.WRAPPER_SHARE).parent
        if share_dir.is_dir():
            share_dir.rmdir()
        for directory in self.MANAGED_DIRS:
            if os.path.isdir(directory):
                shutil.rmtree(directory)

    def populate_stub_tree(self, broken_go=False):
        stub = '#!/bin/sh\nprintf "stub %s %s\\n" "$(basename "$0")" "$*"\n'
        layout = {
            "/usr/local/rustup/toolchains/1.96.1-stub-x86_64-unknown-linux-gnu/bin": ("cargo", "rustc"),
            "/usr/local/cargo/bin": ("cargo", "rustc", "rustup"),
            "/usr/local/go/bin": ("gofmt",),
        }
        for directory, names in layout.items():
            for name in names:
                path = pathlib.Path(directory) / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(stub, encoding="utf-8")
                path.chmod(0o755)
        go_stub = pathlib.Path("/usr/local/go/bin/go")
        go_stub.write_text(
            "#!/bin/sh\nexit 1\n" if broken_go else self.go_stub_source(),
            encoding="utf-8",
        )
        go_stub.chmod(0o755)
        # Mirror the two COPY directives of the Dockerfile anchors section.
        pathlib.Path(self.WRAPPER_SHARE).parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(ROOT / "pebble4lunarwing/scripts/rustup-wrapper.sh", self.WRAPPER_SHARE)
        shutil.copy(ROOT / "pebble4lunarwing/scripts/toolchain-profile.sh", self.PROFILE_D)

    def go_stub_source(self):
        """WI#1346: the probe asserts the pinned version and an offline build,
        so the stub go answers both from the Dockerfile's own pin (never a
        second literal that could drift) and refuses the wrong environment."""
        version = pinned_go_version((ROOT / "pebble4lunarwing/Dockerfile").read_text(encoding="utf-8"))
        return (
            "#!/bin/sh\n"
            'case "$1" in\n'
            "  version)\n"
            f'    printf "go version go{version} linux/%s\\n" "$(dpkg --print-architecture)"\n'
            "    ;;\n"
            "  run)\n"
            '    [ "${GOTOOLCHAIN:-}" = "local" ] || { echo "stub go: GOTOOLCHAIN not local" >&2; exit 1; }\n'
            '    [ "${GOPROXY:-}" = "off" ] || { echo "stub go: GOPROXY not off" >&2; exit 1; }\n'
            '    [ -f "${2:-}" ] || { echo "stub go: ${2:-} missing" >&2; exit 1; }\n'
            '    printf "stub %s %s\\n" "$(basename "$0")" "$*"\n'
            "    ;;\n"
            "  *)\n"
            '    printf "stub %s %s\\n" "$(basename "$0")" "$*"\n'
            "    ;;\n"
            "esac\n"
        )

    def run_block(self):
        dockerfile = (ROOT / "pebble4lunarwing/Dockerfile").read_text(encoding="utf-8")
        with tempfile.NamedTemporaryFile("w", suffix=".sh", delete=False) as handle:
            handle.write(extract_anchor_run_block(dockerfile))
            script = handle.name
        self.addCleanup(os.unlink, script)
        env = {
            "PATH": "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            "HOME": "/root",
            "WITH_TOOLCHAINS": "true",
        }
        return subprocess.run(["dash", script], env=env, capture_output=True, text=True, check=False)

    def test_run_block_proves_both_spawn_shapes(self):
        self.populate_stub_tree()
        result = self.run_block()
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        # The block really ran (a never-true guard must fail this test):
        # symlinks and wrapper installed, GOPATH/bin pre-created.
        for link in self.MANAGED_LINKS:
            with self.subTest(link=link):
                self.assertTrue(os.path.lexists(link))
        self.assertTrue(os.path.isdir("/root/go/bin"))
        # Leg 1 (login shell): the profile.d snippet restored the image PATH
        # order — cargo via the rustup proxies, go via the GOROOT restore.
        self.assertIn("/usr/local/cargo/bin/cargo", result.stdout)
        self.assertIn("/usr/local/go/bin/go", result.stdout)
        # Leg 2 (env -i): only the /usr/local/bin symlinks + wrapper resolve.
        self.assertIn("/usr/local/bin/cargo", result.stdout)
        self.assertIn("/usr/local/bin/go", result.stdout)
        self.assertIn("stub cargo --version", result.stdout)

    def test_run_block_fails_loudly_when_a_probe_fails(self):
        # A `|| true` on either proof leg must turn this red.
        self.populate_stub_tree(broken_go=True)
        result = self.run_block()
        self.assertNotEqual(result.returncode, 0, result.stdout)


class WorkerGoToolchainPinTests(unittest.TestCase):
    """WI#1346: every optional toolchain worker image must install the same
    supported Go release, with matching per-architecture checksums, and must
    prove that pin at build time instead of only printing `go version`.

    Checksums were rechecked against https://go.dev/dl/?mode=json on
    2027-01-02; the unsupported 1.24.3 archive they replace stopped
    receiving upstream fixes when Go 1.26 shipped (2026-02-10).
    """

    LANES = (
        "kimicode4lunarwing",
        "opencode4lunarwing",
        "opencode2.4lunarwing",
        "pebble4lunarwing",
    )
    GO_VERSION = "1.27.5"
    GO_SHA = {
        "amd64": "174b28eaedab04ef98bf14ee72d24122d14f66fcde618c76028b61d9f88fff91",
        "arm64": "6646f0fca41f88090aef3ebbfc2b93a80b33c329f16f8a140302809eea0ebbdb",
    }
    VERSION_ASSERT = f'= "go version go{GO_VERSION} linux/$(dpkg --print-architecture)" ]'

    def dockerfile(self, lane: str) -> str:
        return (ROOT / lane / "Dockerfile").read_text(encoding="utf-8")

    def test_every_lane_installs_one_pinned_archive(self):
        for lane in self.LANES:
            with self.subTest(lane=lane):
                text = self.dockerfile(lane)
                versions = set(re.findall(r"go\.dev/dl/go([0-9][0-9.]*)\.linux-", text))
                self.assertEqual(versions, {self.GO_VERSION})
                for arch, digest in self.GO_SHA.items():
                    self.assertIn(f"{arch}) GO_SHA={digest} ;;", text)
                self.assertIn('*) echo "unsupported Go architecture" >&2; exit 1 ;;', text)
                # Checksum verification must stay ahead of extraction.
                self.assertLess(
                    text.index('echo "${GO_SHA}  /tmp/go.tgz" | sha256sum -c -'),
                    text.index("tar -C /usr/local -xzf /tmp/go.tgz"),
                )

    def test_every_lane_proves_the_pin_and_an_offline_build(self):
        for lane in self.LANES:
            with self.subTest(lane=lane):
                text = self.dockerfile(lane)
                self.assertIn("GOTOOLCHAIN=local", text)
                self.assertIn(self.VERSION_ASSERT, text)
                self.assertIn("GOPROXY=off", text)
                self.assertIn("go run main.go", text)

    def test_shared_pebble_probe_carries_the_version_assert(self):
        self.assertIn(self.VERSION_ASSERT, TOOLCHAIN_PROBE)

    def test_operator_guide_names_the_current_pin(self):
        guide = (ROOT / "docs/ops/WORKER-CONTAINERS.md").read_text(encoding="utf-8")
        self.assertIn(f"Go {self.GO_VERSION}", guide)
        self.assertNotIn("Go 1.24.3", guide)


class BuildInputInventoryTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        for path in ("worker/Cargo.toml", "worker/Cargo.lock", "worker/upstream/Cargo.lock"):
            target = self.root / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text("", encoding="utf-8")
        (self.root / "worker/Dockerfile").write_text("COPY worker/upstream/Cargo.lock /tmp/patched.lock\n", encoding="utf-8")
        self.inventory = self.root / "deliverables.json"
        self.data = {
            "schema": 1,
            "deliverables": [{"name": "worker", "status": "production", "owner": "workers",
                              "manifest": "worker/Cargo.toml", "lockfile": "worker/Cargo.lock",
                              "targets": ["worker"], "ci": ["ci-config"], "triggers": ["worker/**"]}],
            "build_inputs": [{"name": "patched-lock", "kind": "cargo-lock-override", "owner": "workers",
                              "consumer": "worker", "lockfile": "worker/upstream/Cargo.lock",
                              "dockerfile": "worker/Dockerfile", "ci": ["ci-config", "worker-candidate"],
                              "triggers": ["worker/**"]}],
        }
        self.jobs = {"ci-config": {}, "worker-candidate": {"extends": ".worker-candidate"}, "standalone-deliverables": {}}

    def errors(self):
        self.inventory.write_text(json.dumps(self.data), encoding="utf-8")
        errors = []
        with mock.patch.object(config, "ROOT", self.root), mock.patch.object(config, "DELIVERABLES", self.inventory):
            config.validate_deliverables_manifest(self.jobs, errors)
        return errors

    def test_lock_override_does_not_need_sibling_manifest(self):
        self.assertFalse((self.root / "worker/upstream/Cargo.toml").exists())
        self.assertEqual(self.errors(), [])

    def test_unclassified_lock_still_blocks_ci(self):
        self.data["build_inputs"] = []
        self.assertTrue(any("missing from" in error for error in self.errors()))

    def test_unrelated_lock_is_not_exempted(self):
        (self.root / "unclassified").mkdir()
        (self.root / "unclassified/Cargo.lock").touch()
        self.assertTrue(any("unclassified/Cargo.lock" in error for error in self.errors()))

    def test_build_input_coverage_is_required(self):
        for ci in (["ci-config"], ["worker-candidate"], ["ci-config", "missing-job"],
                   ["ci-config", "worker-candidate", "standalone-deliverables"]):
            with self.subTest(ci=ci):
                self.data["build_inputs"][0]["ci"] = ci
                self.assertTrue(self.errors())

    def test_missing_unsafe_or_unconsumed_input_rejected(self):
        for key, value in (("lockfile", "../outside/Cargo.lock"), ("dockerfile", "missing/Dockerfile"),
                           ("consumer", "missing"), ("kind", "ignore"), ("triggers", ["elsewhere/**"])):
            with self.subTest(key=key):
                original = self.data["build_inputs"][0][key]
                self.data["build_inputs"][0][key] = value
                self.assertTrue(self.errors())
                self.data["build_inputs"][0][key] = original
        (self.root / "worker/Dockerfile").write_text("COPY another/Cargo.lock /tmp/lock\n", encoding="utf-8")
        self.assertTrue(any("not copied" in error for error in self.errors()))

    def test_duplicate_classification_rejected(self):
        self.data["build_inputs"].append(copy.deepcopy(self.data["build_inputs"][0]))
        self.assertTrue(any("declared twice" in error for error in self.errors()))


class TrackedLockfileCollectionTests(unittest.TestCase):
    """WI#495 OX-4: the lockfile inventory reads git's tracked truth, so a
    developer-local untracked `.cargo/git/checkouts/*` cache cannot turn a
    dirty checkout red while the runner's clean tree stays green."""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)

    def collect(self, tracked):
        with mock.patch.multiple(
            config, ROOT=self.root, git_tracked_lockfiles=lambda: tracked
        ):
            return config.collect_tracked_lockfiles()

    def plant(self, relative: str) -> None:
        target = self.root / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text("", encoding="utf-8")

    def test_untracked_scratch_lockfiles_are_not_collected(self):
        self.plant("ic/Cargo.lock")
        self.plant(".cargo/git/checkouts/dep/abc/Cargo.lock")
        self.assertEqual(self.collect({"ic/Cargo.lock"}), {"ic/Cargo.lock"})

    def test_vendor_lockfiles_stay_excluded(self):
        self.assertEqual(
            self.collect({"ic/vendor/dep/Cargo.lock", "pebble/Cargo.lock"}),
            {"pebble/Cargo.lock"},
        )

    def test_glob_fallback_matches_the_clean_tree(self):
        self.plant("ic/Cargo.lock")
        self.plant("pebble/Cargo.lock")
        self.plant("ic/vendor/dep/Cargo.lock")
        self.assertEqual(self.collect(None), {"ic/Cargo.lock", "pebble/Cargo.lock"})


if __name__ == "__main__":
    unittest.main()
