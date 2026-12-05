#!/usr/bin/env python3
"""WI#1044: the satellite sweep must survive a github.com outage.

Master pipeline 9297 failed the blocking satellite-advisory-sweep job on a
transient advisory-db fetch loss (`Failed to connect to github.com port 443`)
with no fallback, so one network blip red the whole release audit even though
every other root audited fine against the cached db.

These tests execute the real sweep against scripted PATH stubs: the online
attempt for one root dies with the exact github-unreachable diagnostic and the
sweep must retry that root once with cargo-deny's global --offline flag,
labelling the verdict as cached-db evidence. A real advisory verdict is never
retried; a root whose offline retry also fails still fails; a clean root is
never retried. The attempt counts are asserted, not inferred.
"""

import os
import pathlib
import subprocess
import tempfile
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[2]
SWEEP = ROOT / ".gitlab/scripts/check-satellite-advisories.sh"

FETCH_FAILURE = (
    "failed to fetch advisory database https://github.com/RustSec/advisory-db with cli:\n"
    'failed to fetch latest changes: ["-C", "/cache/advisory-db-0", "fetch", "--depth=1"]\n'
    "fatal: unable to access 'https://github.com/RustSec/advisory-db/': "
    "Failed to connect to github.com port 443 after 133367 ms: Couldn't connect to server"
)


class SatelliteAdvisoryRetryTests(unittest.TestCase):
    """The sweep falls back to the cached db instead of failing a root."""

    GIT_STUB = """#!/bin/sh
case " $* " in
    *" rev-parse --show-toplevel "*)
        printf '%s\\n' "$FAKE_ROOT"
        ;;
    *" ls-files "*)
        printf '%s\\n' 'a/Cargo.lock' 'z/Cargo.lock' 'pebble4lunarwing/upstream/Cargo.lock'
        ;;
    *" rev-parse HEAD "*)
        printf '%s\\n' '0123456789abcdef0123456789abcdef01234567'
        ;;
    *" log -1 --format=%cs "*)
        printf '%s\\n' '2026-12-04'
        ;;
    *)
        echo "unexpected git invocation: $*" >&2
        exit 2
        ;;
esac
"""

    # Behavior is keyed by root and by whether --offline is present. Every
    # invocation's root and offline state is logged for the attempt asserts.
    CARGO_DENY_STUB = """#!/bin/sh
offline=no
root=unknown
# --manifest-path <path>/<root>/Cargo.toml; --offline is a global flag.
while [ $# -gt 0 ]; do
    case "$1" in
        --offline)
            offline=yes
            ;;
        --manifest-path)
            root=$(basename "$(dirname "$2")")
            shift
            ;;
    esac
    shift
done
printf '%s %s\\n' "$root" "$offline" >> "$STUB_STATE/attempts"
mode=$(awk -v r="$root" -v o="$offline" '$1 == r && $2 == o { print $3 }' "$STUB_STATE/modes")
case "${mode:-ok}" in
    ok)
        echo "advisories ok, bans ok"
        ;;
    fetchfail)
        printf '%s\\n' "$FETCH_FAILURE_TEXT"
        exit 1
        ;;
    advisory)
        echo "error[vulnerability]: RUSTSEC-0000-0000 test vulnerability"
        exit 1
        ;;
    *)
        echo "unexpected mode $mode for $root/$offline" >&2
        exit 2
        ;;
esac
"""

    CARGO_AUDIT_STUB = """#!/bin/sh
echo 'advisories ok'
"""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.base = pathlib.Path(temporary.name)
        self.root = self.base / "repo"
        (self.root / "ic").mkdir(parents=True)
        (self.root / "ic/deny.toml").write_text("[advisories]\n", encoding="utf-8")
        for name in ("a", "z"):
            (self.root / name).mkdir()
            (self.root / name / "Cargo.toml").write_text("[package]\nname = \"x\"\n", encoding="utf-8")
        (self.root / "pebble4lunarwing/upstream").mkdir(parents=True)
        (self.root / "pebble4lunarwing/upstream/Cargo.lock").write_text("# lock\n", encoding="utf-8")
        self.cargo_home = self.base / "cargo"
        (self.cargo_home / "advisory-dbs/advisory-db-test").mkdir(parents=True)
        self.state = self.base / "state"
        self.state.mkdir()
        self.stub_bin = self.base / "bin"
        self.stub_bin.mkdir()
        self._stub("git", self.GIT_STUB)
        self._stub("taskset", '#!/bin/sh\nshift 2\nexec "$@"\n')
        self._stub("timeout", '#!/bin/sh\nshift\nexec "$@"\n')
        self._stub("cargo-deny", self.CARGO_DENY_STUB)
        self._stub("cargo-audit", self.CARGO_AUDIT_STUB)

    def _stub(self, name, text):
        path = self.stub_bin / name
        path.write_text(text, encoding="utf-8")
        path.chmod(0o755)

    def run_sweep(self, modes):
        (self.state / "attempts").write_text("", encoding="utf-8")
        (self.state / "modes").write_text("\n".join(modes) + "\n", encoding="utf-8")
        env = dict(os.environ)
        env.update(
            {
                "PATH": f"{self.stub_bin}:{os.environ['PATH']}",
                "FAKE_ROOT": str(self.root),
                "STUB_STATE": str(self.state),
                "FETCH_FAILURE_TEXT": FETCH_FAILURE,
                "CARGO_HOME": str(self.cargo_home),
            }
        )
        return subprocess.run(
            ["bash", str(SWEEP)],
            cwd=self.root,
            capture_output=True,
            text=True,
            env=env,
            timeout=120,
        )

    def attempts(self):
        return (self.state / "attempts").read_text(encoding="utf-8").splitlines()

    def attempts_for(self, root):
        return [line for line in self.attempts() if line.startswith(f"{root} ")]

    def test_fetch_failure_falls_back_to_cached_db_and_passes(self):
        result = self.run_sweep(["z no fetchfail", "z yes ok"])
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 0, output)
        self.assertEqual(self.attempts_for("z"), ["z no", "z yes"])
        self.assertIn("RETRY z (advisory-db fetch failed; retrying offline against the cached db)", result.stderr)
        self.assertIn("OK   z (audited against the cached db: fetch failed, offline retry)", result.stdout)
        self.assertIn("1 root(s) audited against the cached db only", result.stdout)
        # The shared db commit is still reported so the label names the revision.
        self.assertIn("advisory-db commit: 0123456789abcdef", result.stdout)
        # The Pebble override audit still runs and passes.
        self.assertIn("OK   pebble4lunarwing/upstream/Cargo.lock (cargo-audit)", result.stdout)

    def test_clean_root_is_not_retried(self):
        result = self.run_sweep(["z no fetchfail", "z yes ok"])
        self.assertEqual(self.attempts_for("a"), ["a no"])
        self.assertEqual(self.attempts_for("pebble4lunarwing"), [])

    def test_fetch_failure_twice_fails_the_root(self):
        result = self.run_sweep(["z no fetchfail", "z yes fetchfail"])
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.attempts_for("z"), ["z no", "z yes"])
        self.assertIn("FAIL z (online fetch and cached-db offline retry both failed)", result.stdout)
        self.assertIn("failed to fetch advisory database", result.stdout)
        # The failed root is not also reported as cached-db evidence.
        self.assertNotIn("OK   z", result.stdout)

    def test_real_advisory_verdict_is_not_retried(self):
        result = self.run_sweep(["z no advisory"])
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.attempts_for("z"), ["z no"])
        self.assertIn("FAIL z", result.stdout.splitlines())
        self.assertIn("RUSTSEC-0000-0000", result.stdout)
        self.assertNotIn("RETRY", result.stderr)
        self.assertIn("0 root(s) audited against the cached db only", result.stdout)

    def test_offline_flag_precedes_the_deny_subcommand(self):
        """cargo-deny --offline is a global flag; on `check` it errors out."""
        text = SWEEP.read_text(encoding="utf-8")
        self.assertIn('"$deny_bin" deny \\\n        "${deny_extra[@]}"', text)


if __name__ == "__main__":
    unittest.main()
