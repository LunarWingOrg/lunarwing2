#!/usr/bin/env python3

import ast
import calendar
import datetime
import fnmatch
import hashlib
import json
import pathlib
import posixpath
import re
import shlex
import subprocess
import sys
import tomllib

import yaml


ROOT = pathlib.Path(__file__).resolve().parents[2]
ROOT_CONFIG = ROOT / ".gitlab-ci.yml"
README = ROOT / ".gitlab" / "README.md"
TOOLCHAIN = ROOT / "ic" / "rust-toolchain.toml"
WORKSPACE_MANIFEST = ROOT / "ic" / "Cargo.toml"
CARGO_CONFIG = ROOT / ".cargo" / "config.toml"
DEFAULTS = ROOT / ".gitlab" / "ci" / "defaults.yml"
MT_ADMIN_WORKER_CONFIG = ROOT / "ic" / "scripts" / "mt-admin-lib" / "09-worker-config.sh"
MT_ADMIN_TENANT_BUILD = ROOT / "ic" / "scripts" / "mt-admin-lib" / "05-tenant-build.sh"
MT_ADMIN_SCRIPT = ROOT / "ic" / "scripts" / "lunarwing-mt-admin.sh"
REVIEWED_PG_IMAGE = (
    "docker.io/pgvector/pgvector:pg16@sha256:"
    "484e838076e04939d27d3e176e91c86eea96236126023be8d3059761122e579f"
)
# WI#1126: the digest alone identifies the reviewed build, so a pin is accepted
# under any registry prefix and with or without a tag in front of it.
REVIEWED_PG_DIGEST = REVIEWED_PG_IMAGE.partition("@")[2].partition(":")[2]
DEV_PG_IMAGE_DEFAULT = "${LUNARWING_DEV_PG_IMAGE:-" + REVIEWED_PG_IMAGE + "}"
DEV_COMPOSE = ROOT / "ic" / "docker-compose.yml"
XMPP_TEST_ENV = ROOT / "ic" / "scripts" / "lunarwing-xmpp-test-env.sh"
EXTERNAL_WORKER_SOURCE = ROOT / "ic" / "src" / "orchestrator" / "external_worker.rs"
OPENCODE_DOCKERFILE = ROOT / "opencode4lunarwing" / "Dockerfile"
OPENCODE2_DOCKERFILE = ROOT / "opencode2.4lunarwing" / "Dockerfile"
KIMI_DOCKERFILE = ROOT / "kimicode4lunarwing" / "Dockerfile"
KIMI_CLI_LOCK = ROOT / "kimicode4lunarwing" / "kimi-cli" / "package-lock.json"
# WI#1190: the reviewed version -> source-commit map and the in-image gate
# that enforces it. The kimi lane installs an npm tarball, so its commit pin
# is provenance metadata rather than an install path; the map is what ties the
# commit to the version.
KIMI_SOURCE_REF_MAP = ROOT / "kimicode4lunarwing" / "kimi-cli" / "source-ref.json"
KIMI_SOURCE_REF_GATE = ROOT / "kimicode4lunarwing" / "kimi-cli" / "verify-source-ref.mjs"
KIMI_PACKAGE = "@moonshot-ai/kimi-code"
# Shapes a reviewed tarball and digest must have. The digest is npm's
# subresource-integrity form for sha512: 64 raw bytes in base64, so 86
# characters plus the two padding characters.
KIMI_REVIEWED_FIELD_SHAPES = {
    "tarball": re.compile(r"https://registry\.npmjs\.org/[^\s]+\.tgz"),
    "integrity": re.compile(r"sha512-[A-Za-z0-9+/]{86}=="),
}
PEBBLE_DOCKERFILE = ROOT / "pebble4lunarwing" / "Dockerfile"
LUNARDEPTH_DOCKERFILE = ROOT / "lunardepth4lunarwing" / "Dockerfile"
SANDBOX_DOCKERFILE = ROOT / "ic" / "docker" / "sandbox.Dockerfile"
SANDBOX_SNAPSHOT_OVERRIDE = "LUNARWING_MT_SANDBOX_DEBIAN_SNAPSHOT"
# Newest snapshot a shipped release carries. Bump it in the same commit
# as a refresh; release_snapshot_floor() keeps it from going stale.
SNAPSHOT_CVE_FLOOR = "20261205T023315Z"
WORKER_BUILD_SCRIPT = ROOT / ".gitlab" / "scripts" / "build-worker-image.sh"
DELIVERABLES = ROOT / ".gitlab" / "deliverables.json"
TRIVY_IGNORE = ROOT / ".gitlab" / "trivy-ignore"
TRIVY_IGNORE_ENTRY = re.compile(r"^CVE-\d{4}-\d{4,} exp:\d{4}-\d{2}-\d{2}$")
TRIVY_IGNORE_MAX_EXPIRY_MONTHS = 6
TRIVY_GATE_COMMAND = (
    'trivy image --config /dev/null --skip-version-check --ignorefile "$CI_PROJECT_DIR/.gitlab/trivy-ignore" '
    "--exit-code 1 --severity CRITICAL "
)
TRIVY_SCAN_VARIABLES = {"TRIVY_CACHE_DIR", "TRIVY_NO_PROGRESS", "TRIVY_PASSWORD", "TRIVY_USERNAME"}
# MR !1750 review (run 162): the run-143 JP-1 prototype pinned only a prefix
# of one gate line and read only the template's own script and variables. A
# suffix (--ignore-unfixed, --exit-code 0, || true), an earlier `exit 0` or
# `export TRIVY_...` line, a before_script, a scan job's own script,
# variables or allow_failure, or a second extends parent all kept it green.
# Every scan job's extends-resolved script and inputs are pinned exactly, and
# the jobs may add only their needs wiring. A deliberate change edits these
# constants in the same commit.
WORKER_SCAN_SCRIPT = [
    """if [ ! -f ./worker-image.env ]; then
  echo "ERROR: worker-image.env is missing — the candidate job for this worker failed or did not publish an image." >&2
  echo "       Finish the matching worker-*-candidate job successfully before retrying this scan." >&2
  exit 1
fi
""",
    "set -a; . ./worker-image.env; set +a",
    'test -n "$WORKER_IMAGE_REF" && test -n "$WORKER_IMAGE_DIGEST"',
    # The trivy_with_retry wrapper is pinned line-for-line to catch any drift
    # between the retry shipped in containers.yml and the gate the validator
    # enforces (MR !1854 review, run 192, MX-1: retry on the 429 auth throttle,
    # not cross-lane stagger).
    r"""trivy_with_retry() {
  _tsr_attempt=1
  _tsr_max=4
  _tsr_log="$(mktemp)" || return 1
  # Fail-closed: success is only an explicit 0 recorded by the run.
  # A missing, empty or non-numeric status file (mktemp failure,
  # read-only temp dir, errexit suspended by an if/&&/|| context)
  # must return failure, never a silent success.
  while [ "$_tsr_attempt" -le "$_tsr_max" ]; do
    # tee keeps trivy streaming into the job trace; the rc file records
    # the real exit status because the pipeline's own status is tee's
    # (no pipefail in POSIX sh) — an `if cmd` guard here would capture
    # the if-statement's status and mask a real failure as success.
    _tsr_rc="$(mktemp)" || { rm -f "$_tsr_log"; return 1; }
    { "$@" 2>&1 || printf '%s\n' "$?" > "$_tsr_rc"; } | tee "$_tsr_log"
    if [ ! -f "$_tsr_rc" ] || [ ! -r "$_tsr_rc" ]; then
      rm -f "$_tsr_log" "$_tsr_rc"
      echo "trivy_with_retry: status file unavailable — failing closed" >&2
      return 1
    fi
    _tsr_status=""
    IFS= read -r _tsr_status < "$_tsr_rc" || true
    # An empty (but existing) status file means the run recorded no
    # failure: that is explicit success. A non-numeric status is
    # corruption and fails closed.
    case "$_tsr_status" in
      '') _tsr_status=0 ;;
      *[!0-9]*)
        rm -f "$_tsr_log" "$_tsr_rc"
        echo "trivy_with_retry: non-numeric exit status recorded — failing closed" >&2
        return 1
        ;;
    esac
    if [ "$_tsr_attempt" -lt "$_tsr_max" ] && grep -qE '429 Too Many Requests|DENIED: access forbidden|too many requests' "$_tsr_log"; then
      _tsr_delay=$((_tsr_attempt * 60))
      echo "registry scan attempt $_tsr_attempt/$_tsr_max hit the transient registry-auth throttle; retrying in ${_tsr_delay}s" >&2
      sleep "$_tsr_delay"
      _tsr_attempt=$((_tsr_attempt + 1))
    else
      rm -f "$_tsr_log" "$_tsr_rc"
      return "$_tsr_status"
    fi
  done
  # Loop exhausted without a verdict (unreachable; kept fail-closed).
  rm -f "$_tsr_log"
  return 1
}
""",
    'rm -rf "$TRIVY_CACHE_DIR"',
    'trivy_with_retry trivy image --config /dev/null --skip-version-check --format template --template "@/contrib/gitlab.tpl" '
    '--output gl-container-scanning-report.json "$WORKER_IMAGE_REF@$WORKER_IMAGE_DIGEST"',
    'trivy_with_retry '
    + TRIVY_GATE_COMMAND
    + '--format json --output worker-vulnerabilities.json "$WORKER_IMAGE_REF@$WORKER_IMAGE_DIGEST"',
    'trivy_with_retry trivy image --config /dev/null --skip-version-check --format cyclonedx --output worker-sbom.cdx.json '
    '"$WORKER_IMAGE_REF@$WORKER_IMAGE_DIGEST"',
]
WORKER_SCAN_PINNED_VALUES = {
    "image": {
        "name": "docker.io/aquasec/trivy:0.76.1@sha256:790fd66d1697395d8693d1acaa1ea702406a20f109b6fc7bac8db623eca6c06c",
        "entrypoint": [""],
    },
    "tags": ["container-build"],
    # Pinned with the retry itself (item 70): the bounded scan auto-retry is
    # deliberate — transient runner kills (pipeline 5263's exit-137 SIGKILL
    # mid SBOM) must not require a manual re-run of a read-only job — and a
    # wider or narrower policy needs the same reviewed tuple update.
    "retry": {"max": 1, "when": ["always"]},
    "variables": {
        "TRIVY_CACHE_DIR": "$CI_PROJECT_DIR/.trivy-cache",
        "TRIVY_NO_PROGRESS": "true",
        "TRIVY_PASSWORD": "$CI_REGISTRY_PASSWORD",
        "TRIVY_USERNAME": "$CI_REGISTRY_USER",
    },
}
WORKER_SCAN_EFFECTIVE_KEYS = frozenset({
    "artifacts", "image", "needs", "retry", "rules", "script", "stage",
    "tags", "timeout", "variables",
})
WORKER_SCAN_JOB_KEYS = frozenset({"extends", "needs"})
DELIVERABLE_STATUSES = {"production", "experimental", "fixture", "mirror", "retired", "staging"}
DELIVERABLE_REQUIRED_KEYS = ("name", "status", "owner", "manifest", "lockfile", "targets", "ci", "triggers")
# WI#809: the tool registry is the compile list a tenant build uses, and
# wasm-tools-check.py derives its own plan from deliverables.json `ci` — the
# two are cross-checked by validate_tool_compile_coverage.
WASM_TOOL_REGISTRY = ROOT / "ic" / "registry" / "tools"
WASM_TOOL_PLAN_JOB = "wasm-tools-check"
WASM_TOOL_PLAN_RUNNER = ".gitlab/scripts/wasm-tools-check.py"
STANDALONE_SIDECAR_PLAN_JOB = "standalone-sidecars-check"
STANDALONE_SIDECAR_PLAN_RUNNER = ".gitlab/scripts/standalone-sidecars-check.py"
# WI#988: a production deliverable whose manifest lives here is a standalone
# sidecar and must opt into the standalone-deliverables lane; dropping the
# opt-in must not remove it from the compile gate.
STANDALONE_SIDECAR_MANIFEST_ROOT = "projects"
# WI#988: the WASM plan runner only builds registry tool crates, whose sources
# live under ic/tools-src/ (some through the tracked gotify symlink).
WASM_TOOL_SOURCE_ROOT = "tools-src"
# WI#825: coverage must be a cargo invocation that compiles the crate, not the
# crate's path appearing anywhere in the script text (an echo, a comment, a
# lone `cd`). Only these cargo subcommands produce (or type-check) a build.
CARGO_COMPILE_SUBCOMMANDS = frozenset(
    {"bench", "build", "check", "clippy", "install", "run", "rustc", "test"}
)
CARGO_CI_SCRIPT = "cargo-ci.sh"
# .gitlab/scripts/cargo-ci.sh chdirs into ic/ before it runs cargo.
CARGO_CI_DIRECTORY = "ic"
SHELL_OPERATOR_CHARACTERS = frozenset("();<>|&")
SHELL_ASSIGNMENT = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")
SHELL_PASSTHROUGH_WRAPPERS = frozenset({"builtin", "command", "exec", "nohup", "time"})
SHELL_WRAPPERS = {
    # wrapper: options that consume the next argument, leading positionals
    "env": (frozenset({"--chdir", "--unset", "-C", "-u"}), 0),
    "ionice": (frozenset({"-c", "-n", "-p"}), 0),
    "nice": (frozenset({"-n"}), 0),
    "taskset": (frozenset({"-c", "-p"}), 0),
    "timeout": (frozenset({"-k", "-s", "--kill-after", "--signal"}), 1),
}
SHELLS = frozenset({"bash", "dash", "sh"})
EXPECTED_RUST_VERSION = "1.96.1"
EXPECTED_NORMAL_DEBUG = "line-tables-only"
RELEASE_TAG_PREDICATE = r"^v\d+\.\d+\.\d+\.\d+(-rc[1-9]\d*)?$"
FULL_VALIDATION_RULES = (
    '$LUNARWING_CI_FULL_VALIDATION == "1"',
    '$CI_PIPELINE_SOURCE == "schedule"',
    "$CI_COMMIT_BRANCH == $CI_DEFAULT_BRANCH",
    r"$CI_COMMIT_BRANCH =~ /^aragents\/kimil00p\//",
    "$CI_MERGE_REQUEST_TARGET_BRANCH_NAME == $CI_DEFAULT_BRANCH",
    r"$CI_MERGE_REQUEST_TARGET_BRANCH_NAME =~ /^aragents\/kimil00p\//",
    '$CI_PIPELINE_SOURCE == "push" && $CI_COMMIT_TAG =~ '
    rf'/{RELEASE_TAG_PREDICATE}/ && $CI_COMMIT_REF_PROTECTED == "true"',
)
FULL_VALIDATION_JOBS = (
    "rust-check-postgres",
    "rust-check-libsql",
    "rust-check-all-features",
    "rust-test-libsql",
    "rust-test-libsql-integration",
    "rust-test-wasm-channels",
    "rust-test-kex-policy",
    "rust-test-postgres-integration",
    "cavepony-wasm",
    "architecture-boundaries",
    "rust-clippy-all",
    "cargo-deny",
    "satellite-advisory-sweep",
)
WORKER_NAMES = ("pebble", "opencode", "opencode2", "kimi", "lunardepth")
OPENCODE_BUILD_CONTEXTS = {
    "opencode": "opencode4lunarwing",
    "opencode2": "opencode2.4lunarwing",
}
# WI#806: pebble is the only lane whose manifest is a hand-maintained per-file
# list with no Dockerfile cross-check, and it drifted: entrypoint-split.sh and
# src/task_runner.rs were COPY'd into the image but absent from
# worker-inputs.sha256. Every literal local COPY source under these contexts
# (any stage, files and directory trees) must appear in that lane's manifest.
DOCKERFILE_BUILD_CONTEXTS = {
    "pebble": "pebble4lunarwing",
}
# WI#1167: the two OpenCode lanes build from their own directory, so their
# Dockerfile COPY sources are context-relative (`COPY scripts/ ./scripts/`)
# and carry no repository prefix the #806 check can match. The original audit
# (b1707b5c1) found 29 of 34 v1 and 16 of 53 v2 copies missing from the
# manifests, including 12 build-executed suites. At the base of !3275
# (94e13b5b1), v2 had 40 rows including the Dockerfile and missed 15 of 54.
# OPENCODE_CONTEXT_COPY_LANES resolves sources against the lane's own build
# context instead; OPENCODE_BUILD_CONTEXTS keeps the narrower builder-stage
# scripts/<file> check that both lanes already satisfied.
OPENCODE_CONTEXT_COPY_LANES = {
    "opencode": "opencode4lunarwing",
    "opencode2": "opencode2.4lunarwing",
}
# Fixed build-read inputs of the kimi worker image build (the Dockerfile
# cross-checks kimi-cli/package.json, npm-ci's both package dirs, tsc reads
# tsconfig.json, and the in-build test gate reads entrypoint.sh, hooks/,
# config/, the health server and the runner bind helper; runtime COPYs also
# ship those two and the protocol JSON).
# validate_worker_input_manifest requires all of them plus every
# on-disk kimicode4lunarwing/scripts/*.ts.
KIMI_BUILD_INPUT_CORE = (
    "kimicode4lunarwing/Dockerfile",
    "kimicode4lunarwing/entrypoint.sh",
    "kimicode4lunarwing/health_server.py",
    "kimicode4lunarwing/task_runner_bind.py",
    "kimicode4lunarwing/agent_comm_protocol.json",
    "kimicode4lunarwing/config/config.toml",
    "kimicode4lunarwing/hooks/headless_command_guard.mjs",
    "kimicode4lunarwing/kimi-cli/package.json",
    "kimicode4lunarwing/kimi-cli/package-lock.json",
    # WI#1190: the reviewed version -> commit map and the in-image gate are
    # COPYed into both stages, so they are build inputs and must hash into the
    # promotion evidence alongside the lock they are checked against.
    "kimicode4lunarwing/kimi-cli/source-ref.json",
    "kimicode4lunarwing/kimi-cli/verify-source-ref.mjs",
    "kimicode4lunarwing/scripts/package.json",
    "kimicode4lunarwing/scripts/package-lock.json",
    "kimicode4lunarwing/scripts/tsconfig.json",
)
EXPECTED_INCLUDES = [
    "/.gitlab/ci/workflow.yml",
    "/.gitlab/ci/defaults.yml",
    "/.gitlab/ci/validate.yml",
    "/.gitlab/ci/rust.yml",
    "/.gitlab/ci/integration.yml",
    "/.gitlab/ci/security.yml",
    "/.gitlab/ci/containers.yml",
]
EXPECTED_STAGES = ("validate", "check", "test", "security", "containers")
IMAGE_PATTERN = re.compile(r"@sha256:[0-9a-f]{64}$")
DIGEST_PATTERN = re.compile(r"sha256:([0-9a-f]{64})")
DIRECT_CARGO_PATTERN = re.compile(r"(?:^|[;&|]\s*|\s)cargo(?:\s|$)")
RUST_IMAGE_RE = re.compile(r"rust:([^@]+)@sha256:([0-9a-f]{64})")
VARIABLE_REF_PATTERN = re.compile(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}|\$([A-Za-z_][A-Za-z0-9_]*)")


def load_yaml(path: pathlib.Path) -> dict:
    try:
        with path.open(encoding="utf-8") as stream:
            loaded = yaml.safe_load(stream)
    except yaml.YAMLError as error:
        # MR !1647 review HP-5: custom tags such as `!reference` make
        # yaml.safe_load raise a ConstructorError — fail closed with a clean
        # one-line error (via cli()), not a traceback.
        detail = getattr(error, "problem", None) or str(error).splitlines()[0]
        raise ValueError(f"{path.relative_to(ROOT)}: cannot parse YAML: {detail}") from None
    if not isinstance(loaded, dict):
        raise ValueError(f"{path.relative_to(ROOT)} must contain a YAML mapping")
    return loaded


def image_name(image: object) -> str | None:
    if isinstance(image, str):
        return image
    if isinstance(image, dict) and isinstance(image.get("name"), str):
        return image["name"]
    return None


def collect_variables(configs: list[tuple[pathlib.Path, dict]]) -> dict[str, str]:
    """Collect top-level `variables` with GitLab's precedence: includes
    apply in order and the root file (configs[0]) wins overall. The
    previous root-first order let a root-file override (e.g. an unpinned
    CI_NODE_IMAGE) go unseen here while GitLab used the root value
    (MR !1647 review HP-2)."""
    variables: dict[str, str] = {}
    for _path, config in [*configs[1:], *configs[:1]]:
        declared = config.get("variables")
        if not isinstance(declared, dict):
            continue
        for key, value in declared.items():
            # GitLab's documented hash form (`value:` + `description:`)
            # defines the same variable; keeping only str values let a
            # root-file hash-form CI_NODE_IMAGE replace the include's pinned
            # string unseen (MR !1658 review IA-2).
            if isinstance(value, dict):
                value = value.get("value")
            if isinstance(value, str):
                variables[key] = value
    return variables


def resolve_variables(value: str, variables: dict[str, str], depth: int = 5) -> str:
    result = value
    for _ in range(depth):
        replaced = VARIABLE_REF_PATTERN.sub(
            lambda match: variables.get(match.group(1) or match.group(2), match.group(0)),
            result,
        )
        if replaced == result:
            break
        result = replaced
    return result


def extract_rust_image(
    defaults: dict, job_name: str, variables: dict[str, str]
) -> tuple[str, str] | None:
    rust_job = defaults.get(job_name, {})
    if not isinstance(rust_job, dict):
        return None
    image = image_name(rust_job.get("image"))
    if not image:
        return None
    match = RUST_IMAGE_RE.search(resolve_variables(image, variables))
    if not match:
        return None
    return match.group(1), match.group(2)


def validate_cargo_profiles(defaults: dict, errors: list[str]) -> None:
    if not CARGO_CONFIG.is_file():
        errors.append(".cargo/config.toml missing")
        return

    with CARGO_CONFIG.open("rb") as stream:
        cargo_config = tomllib.load(stream)
    profiles = cargo_config.get("profile", {})
    for profile_name in ("dev", "test"):
        debug = profiles.get(profile_name, {}).get("debug")
        if debug != EXPECTED_NORMAL_DEBUG:
            errors.append(
                f".cargo/config.toml profile.{profile_name}.debug {debug!r} != "
                f"expected {EXPECTED_NORMAL_DEBUG!r}"
            )

    full_debug = profiles.get("full-debug", {})
    if full_debug.get("inherits") != "dev" or full_debug.get("debug") != "full":
        errors.append(".cargo/config.toml profile.full-debug must inherit dev with full debug")

    ci_test_debug = defaults.get("variables", {}).get("CARGO_PROFILE_TEST_DEBUG")
    if ci_test_debug != EXPECTED_NORMAL_DEBUG:
        errors.append(
            f"defaults.yml CARGO_PROFILE_TEST_DEBUG {ci_test_debug!r} != "
            f"expected {EXPECTED_NORMAL_DEBUG!r}"
        )


def extends_template(job: object, template: str) -> bool:
    if not isinstance(job, dict):
        return False
    extended = job.get("extends", [])
    if isinstance(extended, str):
        extended = [extended]
    return isinstance(extended, list) and template in extended


def rule_conditions(job: object) -> list[str]:
    if not isinstance(job, dict) or not isinstance(job.get("rules"), list):
        return []
    return [str(rule.get("if", "")) for rule in job["rules"] if isinstance(rule, dict)]


def matches_full_validation_context(context: dict[str, str]) -> bool:
    source = context.get("source", "")
    branch = context.get("branch", "")
    default_branch = context.get("default_branch", "master")
    tag = context.get("tag", "")
    target = context.get("target", "")
    return (
        context.get("full_validation") == "1"
        or source == "schedule"
        or branch == default_branch
        or bool(re.fullmatch(r"aragents/kimil00p/.+", branch))
        or target == default_branch
        or bool(re.fullmatch(r"aragents/kimil00p/.+", target))
        or (
            source == "push"
            and context.get("protected") == "true"
            and bool(re.fullmatch(RELEASE_TAG_PREDICATE, tag))
        )
    )


def validate_release_gates(merged: dict, defaults: dict, errors: list[str]) -> None:
    template = defaults.get(".full-validation-context")
    conditions = rule_conditions(template)
    active_conditions = tuple(condition for condition in conditions if condition)
    if active_conditions != FULL_VALIDATION_RULES:
        errors.append("full-validation rules differ from the tested canonical predicate")
    release_conditions = [condition for condition in conditions if "CI_COMMIT_TAG" in condition]
    if len(release_conditions) != 1:
        errors.append("full-validation context must contain exactly one release-tag rule")
    elif RELEASE_TAG_PREDICATE not in release_conditions[0]:
        errors.append("full-validation release rule differs from release-version policy")
    if not any("CI_COMMIT_REF_PROTECTED" in condition for condition in release_conditions):
        errors.append("full-validation release rule must require a protected ref")
    if not any("CI_PIPELINE_SOURCE" in condition for condition in release_conditions):
        errors.append("full-validation release rule must require a push pipeline")

    context_matrix = (
        ({"source": "merge_request_event", "target": "master"}, True),
        ({"source": "merge_request_event", "target": "aragents/kimil00p/v2.1.4.0"}, True),
        ({"source": "merge_request_event", "target": "feature/integration"}, False),
        ({"source": "push", "branch": "cmc/g1/v2.1.4.0", "full_validation": "1"}, True),
        ({"source": "push", "branch": "cmc/g1/v2.1.4.0", "full_validation": "0"}, False),
        ({"source": "push", "branch": "master"}, True),
        ({"source": "push", "branch": "aragents/kimil00p/release"}, True),
        ({"source": "schedule", "branch": "maintenance"}, True),
        ({"source": "push", "tag": "v2.1.0.0-rc1", "protected": "true"}, True),
        ({"source": "push", "tag": "v2.1.0.0", "protected": "true"}, True),
        ({"source": "push", "tag": "v2.1.0.0", "protected": "false"}, False),
        ({"source": "web", "tag": "v2.1.0.0", "protected": "true"}, False),
        ({"source": "push", "tag": "release", "protected": "true"}, False),
        ({"source": "push", "branch": "feature/item-28"}, False),
    )
    for context, expected in context_matrix:
        if matches_full_validation_context(context) is not expected:
            errors.append(f"full-validation context self-test failed for {context}")

    for job_name in FULL_VALIDATION_JOBS:
        if not extends_template(merged.get(job_name), ".full-validation-context"):
            errors.append(f"{job_name} must extend .full-validation-context")

    for job_name in ("version-policy", "panic-policy"):
        conditions = rule_conditions(merged.get(job_name))
        release = [condition for condition in conditions if "CI_COMMIT_TAG" in condition]
        if not release or RELEASE_TAG_PREDICATE not in release[0]:
            errors.append(f"{job_name} must run for protected release tags")

    validate_secret_history_advisory(merged, errors)


# WI#1238: the full-history secret scan is advisory by design. The blocking
# gate was retired in v2.2.5.1 because a protected release tag failed on
# historical findings its commit-bound baseline did not pin, so this job must
# stay scheduled-only and allowed to fail, and it must keep walking history
# with the pinned Gitleaks image. Both directions are guarded: dropping
# allow_failure (or a rule-level allow_failure) would resurrect the tag
# treadmill, and dropping the job, its schedule rule or its --log-opts scan
# would leave history unmonitored again.
SECRET_HISTORY_ADVISORY_JOB = "secret-history-advisory"
SECRET_HISTORY_ADVISORY_SCRIPT = ["bash .gitlab/scripts/scan-secret-history.sh"]
SECRET_HISTORY_ADVISORY_KEYS = frozenset(
    {
        "allow_failure", "extends", "image", "needs", "rules", "script",
        "stage", "tags", "variables",
    }
)


def validate_secret_history_advisory(merged: dict, errors: list[str]) -> None:
    """The advisory history scan must stay non-blocking and scheduled-only."""
    job = merged.get(SECRET_HISTORY_ADVISORY_JOB)
    if not isinstance(job, dict):
        errors.append(
            f"{SECRET_HISTORY_ADVISORY_JOB} is missing; nothing scans git "
            "history for secrets once it is gone"
        )
        return
    if job != {
        "extends": ".gitleaks-job",
        "stage": "security",
        "needs": [],
        "allow_failure": True,
        "variables": {"GIT_DEPTH": "0"},
        "rules": [{"if": '$CI_PIPELINE_SOURCE == "schedule"'}, {"when": "never"}],
        "script": SECRET_HISTORY_ADVISORY_SCRIPT,
    }:
        errors.append(
            f"{SECRET_HISTORY_ADVISORY_JOB} job shape differs from its "
            "non-blocking scheduled full-history contract"
        )
    effective = resolve_extends(job, merged)
    if effective.get(EXTENDS_TRUNCATED_KEY):
        errors.append(
            f"{SECRET_HISTORY_ADVISORY_JOB} has an extends chain deeper than "
            "the budget; its advisory shape cannot be verified"
        )
        return
    if effective.get("allow_failure") is not True:
        errors.append(
            f"{SECRET_HISTORY_ADVISORY_JOB} must allow failure; a blocking "
            "history scan is the v2.2.5.1 failure mode"
        )
    if effective.get("rules") != [
        {"if": '$CI_PIPELINE_SOURCE == "schedule"'},
        {"when": "never"},
    ]:
        errors.append(
            f"{SECRET_HISTORY_ADVISORY_JOB} must run only for scheduled pipelines"
        )
    if effective.get("script") != SECRET_HISTORY_ADVISORY_SCRIPT:
        errors.append(
            f"{SECRET_HISTORY_ADVISORY_JOB} must run its pinned history scan script"
        )
    if not set(effective) <= SECRET_HISTORY_ADVISORY_KEYS:
        errors.append(
            f"{SECRET_HISTORY_ADVISORY_JOB} carries keys outside its contract: "
            f"{sorted(set(effective) - SECRET_HISTORY_ADVISORY_KEYS)}"
        )
    if effective.get("variables", {}).get("GIT_DEPTH") != "0":
        errors.append(
            f"{SECRET_HISTORY_ADVISORY_JOB} must keep a full checkout (GIT_DEPTH 0)"
        )

    validate_secret_history_harness(merged, errors)


# The harness proves the scan still works on synthetic fixtures. It runs in the
# same pinned Gitleaks image and is advisory for the same reason: this feature
# must never fail a pipeline. It never runs the scan against this repository's
# own history — only the temporary fixtures the harness builds.
SECRET_HISTORY_HARNESS_JOB = "secret-history-advisory-regression"
SECRET_HISTORY_HARNESS_SCRIPT = ["bash .gitlab/tests/test-secret-history.sh"]
SECRET_HISTORY_HARNESS_RULES = [
    {"if": '$CI_PIPELINE_SOURCE == "merge_request_event"'},
    {"if": '$CI_PIPELINE_SOURCE == "schedule"'},
    {"when": "never"},
]
SECRET_HISTORY_HARNESS_KEYS = frozenset(
    {"allow_failure", "extends", "image", "needs", "rules", "script", "stage", "tags"}
)


def validate_secret_history_harness(merged: dict, errors: list[str]) -> None:
    """The fixture harness must stay non-blocking and never scan this repo."""
    job = merged.get(SECRET_HISTORY_HARNESS_JOB)
    if not isinstance(job, dict):
        errors.append(
            f"{SECRET_HISTORY_HARNESS_JOB} is missing; a scanner regression "
            "would first appear on a schedule"
        )
        return
    if job != {
        "extends": ".gitleaks-job",
        "stage": "security",
        "needs": [],
        "allow_failure": True,
        "rules": SECRET_HISTORY_HARNESS_RULES,
        "script": SECRET_HISTORY_HARNESS_SCRIPT,
    }:
        errors.append(
            f"{SECRET_HISTORY_HARNESS_JOB} job shape differs from its "
            "non-blocking fixture-harness contract"
        )
    effective = resolve_extends(job, merged)
    if effective.get(EXTENDS_TRUNCATED_KEY):
        errors.append(
            f"{SECRET_HISTORY_HARNESS_JOB} has an extends chain deeper than "
            "the budget; its advisory shape cannot be verified"
        )
        return
    if effective.get("allow_failure") is not True:
        errors.append(
            f"{SECRET_HISTORY_HARNESS_JOB} must allow failure; a blocking "
            "history harness is the v2.2.5.1 failure mode"
        )
    if effective.get("rules") != SECRET_HISTORY_HARNESS_RULES:
        errors.append(
            f"{SECRET_HISTORY_HARNESS_JOB} must run only for merge requests "
            "and schedules"
        )
    if effective.get("script") != SECRET_HISTORY_HARNESS_SCRIPT:
        errors.append(
            f"{SECRET_HISTORY_HARNESS_JOB} must run its pinned fixture harness"
        )
    if not set(effective) <= SECRET_HISTORY_HARNESS_KEYS:
        errors.append(
            f"{SECRET_HISTORY_HARNESS_JOB} carries keys outside its contract: "
            f"{sorted(set(effective) - SECRET_HISTORY_HARNESS_KEYS)}"
        )


def validate_opencode2_exposure_verify(merged: dict, errors: list[str]) -> None:
    job = merged.get("worker-opencode2-exposure-verify")
    if not isinstance(job, dict):
        errors.append("worker-opencode2-exposure-verify is missing")
        return
    image = image_name(job.get("image"))
    expected_image = image_name(merged.get(".worker-promotion", {}).get("image"))
    if not image or image != expected_image:
        errors.append("worker-opencode2-exposure-verify must use the promotion's pinned image")
    if job.get("tags") != ["container-build"]:
        errors.append("worker-opencode2-exposure-verify must use the container-build runner")
    if job.get("interruptible") is not False or job.get("retry") != 0:
        errors.append("worker-opencode2-exposure-verify must be non-interruptible with retry: 0")
    if "allow_failure" in job and job["allow_failure"] is not False:
        errors.append("worker-opencode2-exposure-verify must never be optional")
    rules = job.get("rules")
    if not isinstance(rules, list) or len(rules) != 3 or rules[-1] != {"when": "never"}:
        errors.append("worker-opencode2-exposure-verify needs two protected rules and a final never")
    else:
        for rule, marker in zip(rules[:2], ("CI_COMMIT_TAG", "CI_COMMIT_BRANCH"), strict=True):
            if (
                rule.get("when") != "on_success"
                or rule.get("allow_failure") is not False
                or marker not in str(rule.get("if", ""))
                or 'CI_COMMIT_REF_PROTECTED == "true"' not in str(rule.get("if", ""))
                or 'CI_PIPELINE_SOURCE == "push"' not in str(rule.get("if", ""))
            ):
                errors.append(f"worker-opencode2-exposure-verify has an unsafe {marker} rule")
    if job.get("needs") != [{"job": "worker-opencode2-candidate", "artifacts": True}]:
        errors.append("worker-opencode2-exposure-verify must download its exact candidate artifacts")
    script = job.get("script")
    if (
        not isinstance(script, list)
        or len(script) != 3
        or "opencode2-rootfs.tar" not in script[0]
        or "worker-image.env" not in script[0]
        or script[1:] != [
            "set -a; . ./worker-image.env; set +a",
            "python3 .gitlab/scripts/verify-opencode2-exposure-out-of-band.py",
        ]
    ):
        errors.append("worker-opencode2-exposure-verify script drifted from its pinned checks")
    candidate_artifacts = merged.get("worker-opencode2-candidate", {}).get("artifacts", {})
    if "opencode2-rootfs.tar" not in candidate_artifacts.get("paths", []):
        errors.append("worker-opencode2-candidate must publish opencode2-rootfs.tar")
    if candidate_artifacts.get("reports", {}).get("dotenv") != "worker-image.env":
        errors.append("worker-opencode2-candidate must retain its dotenv artifact")
    promotion_needs = merged.get("worker-opencode2-promote", {}).get("needs", [])
    if {"job": "worker-opencode2-exposure-verify", "artifacts": False} not in promotion_needs:
        errors.append("worker-opencode2-promote must hard-need the non-optional verify job")


def validate_lunardepth_exposure_verify(merged: dict, errors: list[str]) -> None:
    job = merged.get("worker-lunardepth-exposure-verify")
    if not isinstance(job, dict):
        errors.append("worker-lunardepth-exposure-verify is missing")
        return
    expected_image = (
        "docker.io/library/node:22.23.4-bookworm-slim@sha256:"
        "4b150b48b4116e2a22f2c39cc27025fbf4f153e2078fd3b14d159fdb5c7279da"
    )
    if image_name(job.get("image")) != expected_image:
        errors.append("worker-lunardepth-exposure-verify must use the pinned Node image")
    if not isinstance(job.get("image"), dict) or job["image"].get("entrypoint") != [""]:
        errors.append("worker-lunardepth-exposure-verify must clear the Node image entrypoint")
    if job.get("tags") != ["container-build"]:
        errors.append("worker-lunardepth-exposure-verify must use the container-build runner")
    if job.get("interruptible") is not False or job.get("retry") != 0:
        errors.append("worker-lunardepth-exposure-verify must be non-interruptible with retry: 0")
    if "allow_failure" in job and job["allow_failure"] is not False:
        errors.append("worker-lunardepth-exposure-verify must never be optional")
    rules = job.get("rules")
    if not isinstance(rules, list) or len(rules) != 3 or rules[-1] != {"when": "never"}:
        errors.append("worker-lunardepth-exposure-verify needs two protected rules and a final never")
    else:
        for rule, marker in zip(rules[:2], ("CI_COMMIT_TAG", "CI_COMMIT_BRANCH"), strict=True):
            if (
                rule.get("when") != "on_success"
                or rule.get("allow_failure") is not False
                or marker not in str(rule.get("if", ""))
                or 'CI_COMMIT_REF_PROTECTED == "true"' not in str(rule.get("if", ""))
                or 'CI_PIPELINE_SOURCE == "push"' not in str(rule.get("if", ""))
            ):
                errors.append(f"worker-lunardepth-exposure-verify has an unsafe {marker} rule")
    if job.get("needs") != [{"job": "worker-lunardepth-candidate", "artifacts": True}]:
        errors.append("worker-lunardepth-exposure-verify must download its exact candidate artifacts")
    expected_script = [
        "set -a; . ./worker-image.env; set +a",
        "mkdir -p /etc/ssl/certs\n"
        "node -e 'require(\"fs\").writeFileSync(\"/etc/ssl/certs/ca-certificates.crt\", "
        "require(\"tls\").rootCertificates.join(\"\\n\") + \"\\n\")'\n"
        "rm -f /etc/apt/sources.list.d/debian.sources\n"
        "printf '%s\\n' \"deb https://snapshot.debian.org/archive/debian/${CI_DEBIAN_SNAPSHOT}/ bookworm main\" "
        "\"deb https://snapshot.debian.org/archive/debian/${CI_DEBIAN_SNAPSHOT}/ bookworm-updates main\" "
        "\"deb https://snapshot.debian.org/archive/debian-security/${CI_DEBIAN_SNAPSHOT}/ bookworm-security main\" "
        "> /etc/apt/sources.list\n"
        "sh .gitlab/scripts/ci-apt-with-retry.sh ca-certificates python3\n",
        "cd lunardepth4lunarwing/scripts",
        "npm ci --ignore-scripts",
        "npx tsc -p tsconfig.json",
        "npm test",
        "cd ../..",
        "python3 .gitlab/scripts/verify-lunardepth-exposure-out-of-band.py",
    ]
    script = job.get("script")
    if not isinstance(script, list) or len(script) != 9 or "lunardepth-rootfs.tar" not in script[0] or script[1:] != expected_script:
        errors.append("worker-lunardepth-exposure-verify script drifted from its pinned checks")
    candidate = merged.get("worker-lunardepth-candidate", {}).get("artifacts", {})
    if "lunardepth-rootfs.tar" not in candidate.get("paths", []):
        errors.append("worker-lunardepth-candidate must publish lunardepth-rootfs.tar")
    if candidate.get("reports", {}).get("dotenv") != "worker-image.env":
        errors.append("worker-lunardepth-candidate must retain its dotenv artifact")
    promotion_needs = merged.get("worker-lunardepth-promote", {}).get("needs", [])
    if {"job": "worker-lunardepth-exposure-verify", "artifacts": False} not in promotion_needs:
        errors.append("worker-lunardepth-promote must hard-need the non-optional verify job")


WORKER_SSH_PROBE_EFFECTIVE_KEYS = frozenset({
    "image", "interruptible", "needs", "retry", "rules", "script", "stage",
    "tags", "timeout", "variables",
})
WORKER_SSH_PROBE_JOB_KEYS = frozenset({"extends", "needs", "variables"})
WORKER_SSH_PROBE_RUNNER = "container-build"
WORKER_SSH_PROBE_STAGE = "containers"
WORKER_SSH_PROBE_PATH_TOKEN = "${WORKER_LANE}-rootfs.tar"
# YAML block scalars strip their common indentation, so the guard is pinned by
# containment the way validate_lunardepth_exposure_verify pins its first step;
# the two commands after it are pinned exactly.
WORKER_SSH_PROBE_SCRIPT_TAIL = [
    "set -a; . ./worker-image.env; set +a",
    'python3 .gitlab/scripts/verify-worker-ssh-client.py --lane "${WORKER_LANE}" '
    '--archive "./${WORKER_LANE}-rootfs.tar"',
]
WORKER_SSH_PROBE_GUARD_TOKENS = (
    "./worker-image.env",
    WORKER_SSH_PROBE_PATH_TOKEN,
    "exit 1",
)

# WI#1097 acceptance item 3: the deliberate negative control. The probe above
# has only ever gone green on a real image because every socket-enabled lane
# ships a client, so the control job exists to observe the gate failing. It is
# pinned the same way the probe is: a control that silently stopped running, or
# that was made optional, would restore exactly the "gate nobody has seen fail"
# state this item closes.
WORKER_SSH_CONTROL_TEMPLATE = ".worker-ssh-negative-control"
WORKER_SSH_CONTROL_SCRIPT = (
    "python3 .gitlab/scripts/negative-control-worker-ssh-client.py "
    '--lane "${WORKER_LANE}" --archive "./${WORKER_LANE}-rootfs.tar"'
)


def worker_ssh_probe_script_errors(label: str, script: object) -> list[str]:
    """The probe's script must refuse a missing export and run the verifier."""
    if (
        not isinstance(script, list)
        or len(script) != 3
        or not isinstance(script[0], str)
        or any(token not in script[0] for token in WORKER_SSH_PROBE_GUARD_TOKENS)
        or script[1:] != WORKER_SSH_PROBE_SCRIPT_TAIL
    ):
        return [f"{label} script drifted from its pinned checks"]
    return []


def candidate_uploads_lane_tar(merged: dict, worker: str) -> bool:
    """True when the lane's candidate publishes the tar the probe reads.

    Candidates either name their tar literally (opencode2, lunardepth) or
    declare the shared glob; both must resolve to this lane's archive or the
    probe would find nothing and fail for the wrong reason.
    """
    candidate = resolve_extends(merged.get(f"worker-{worker}-candidate"), merged)
    paths = candidate.get("artifacts", {}).get("paths", [])
    if not isinstance(paths, list):
        return False
    return any(fnmatch.fnmatch(f"{worker}-rootfs.tar", str(path)) for path in paths)


def worker_ssh_agent_lanes() -> list[str]:
    """Lanes the production allowlist hands SSH_AUTH_SOCK to (WI#1128).

    Read from the mt-admin helper itself rather than restated here: a lane
    list copied into the validator is the drift this gate exists to catch.
    Fails closed to an empty list, which makes every lane look excluded and
    then trips the `enabled` guard in validate_worker_ssh_probe.
    """
    try:
        result = subprocess.run(
            ["bash", "-ec", '. "$1"; worker_ssh_agent_lanes', "bash", str(MT_ADMIN_TENANT_BUILD)],
            capture_output=True, text=True, check=False,
        )
    except OSError:
        return []
    if result.returncode != 0:
        return []
    return [lane for lane in result.stdout.splitlines() if lane.strip()]


def validate_worker_ssh_probe(merged: dict, errors: list[str]) -> None:
    """WI#1128: pin the built-image ssh probe the way the other gates are pinned.

    The gate exists because every earlier ssh assertion proved capability
    against a PATH shim or Dockerfile text, so a lane installing
    openssh-client in a discarded stage shipped no client. What makes it a gate
    is that the lane set follows the production allowlist: a hardcoded list
    would go green the moment the helper gained a lane.
    """
    template = merged.get(".worker-ssh-probe")
    if not isinstance(template, dict):
        errors.append(".worker-ssh-probe template missing")
        return
    if extends_template(merged.get(".worker-promotion"), ".worker-candidate"):
        errors.append(".worker-ssh-probe template must not reuse the candidate template")
    expected_image = image_name(merged.get(".worker-promotion", {}).get("image"))
    if not expected_image or image_name(template.get("image")) != expected_image:
        errors.append(".worker-ssh-probe must use the promotion's pinned image")
    if template.get("tags") != [WORKER_SSH_PROBE_RUNNER]:
        errors.append(".worker-ssh-probe must use the container-build runner")
    if template.get("stage") != WORKER_SSH_PROBE_STAGE:
        errors.append(".worker-ssh-probe must run in the containers stage")
    if template.get("interruptible") is not False or template.get("retry") != 0:
        errors.append(".worker-ssh-probe must be non-interruptible with retry: 0")
    if "allow_failure" in template and template["allow_failure"] is not False:
        errors.append(".worker-ssh-probe must never be optional")
    errors.extend(worker_ssh_probe_script_errors(".worker-ssh-probe", template.get("script")))
    own = sorted(set(template) - WORKER_SSH_PROBE_EFFECTIVE_KEYS)
    if own:
        errors.append(f".worker-ssh-probe must not set {own}")
    rules = template.get("rules")
    if not isinstance(rules, list) or len(rules) != 3 or rules[-1] != {"when": "never"}:
        errors.append(".worker-ssh-probe needs two protected rules and a final never")
    else:
        for rule, marker in zip(rules[:2], ("CI_COMMIT_TAG", "CI_COMMIT_BRANCH"), strict=True):
            condition = str(rule.get("if", ""))
            if (
                rule.get("when") != "on_success"
                or rule.get("allow_failure") is not False
                or marker not in condition
                or 'CI_COMMIT_REF_PROTECTED == "true"' not in condition
                or 'CI_PIPELINE_SOURCE == "push"' not in condition
            ):
                errors.append(f".worker-ssh-probe has an unsafe {marker} rule")

    enabled = worker_ssh_agent_lanes()
    if not enabled:
        errors.append(
            "worker_ssh_agent_lanes could not be read from "
            f"{MT_ADMIN_TENANT_BUILD.relative_to(ROOT)}; the ssh probe lane set is unverifiable"
        )
    # The helper names lanes, not candidate jobs: a lane the allowlist enables
    # must resolve to a probe job, or the requirement silently disappears.
    probed = {
        name[len("worker-"):-len("-ssh-probe")]
        for name, job in merged.items()
        if isinstance(job, dict)
        and extends_template(job, ".worker-ssh-probe")
        and name.startswith("worker-")
        and name.endswith("-ssh-probe")
    }
    for lane in enabled:
        if lane not in probed:
            errors.append(
                f"lane {lane} receives SSH_AUTH_SOCK but has no worker-{lane}-ssh-probe job"
            )
    for worker in WORKER_NAMES:
        name = f"worker-{worker}-ssh-probe"
        job = merged.get(name)
        if not isinstance(job, dict):
            errors.append(f"{name} is missing")
            continue
        own = sorted(set(job) - WORKER_SSH_PROBE_JOB_KEYS)
        if own:
            errors.append(
                f"{name} must not set job keys {own}; only extends, needs and "
                "variables may differ from .worker-ssh-probe"
            )
        if job.get("extends") not in (".worker-ssh-probe", [".worker-ssh-probe"]):
            errors.append(f"{name} must extend exactly .worker-ssh-probe and nothing else")
        if job.get("variables") != {"WORKER_LANE": worker}:
            errors.append(f"{name} must set exactly WORKER_LANE={worker}")
        if job.get("needs") != [{"job": f"worker-{worker}-candidate", "artifacts": True}]:
            errors.append(f"{name} must download its exact candidate artifacts")
        promotion_needs = merged.get(f"worker-{worker}-promote", {}).get("needs", [])
        if {"job": name, "artifacts": False} not in promotion_needs:
            errors.append(f"worker-{worker}-promote must hard-need the non-optional {name}")
        errors.extend(worker_ssh_probe_script_errors(name, resolve_extends(job, merged).get("script")))
        if not candidate_uploads_lane_tar(merged, worker):
            errors.append(
                f"worker-{worker}-candidate must publish {worker}-rootfs.tar; "
                f"{name} has nothing to probe"
            )


def validate_worker_ssh_negative_control(merged: dict, errors: list[str]) -> None:
    """WI#1097 acceptance item 3: pin the gate's negative control.

    The probe gate (validate_worker_ssh_probe) has only ever gone green, because
    every socket-enabled lane ships a client today — a gate no pipeline has
    observed to fail is the same as one that cannot fail, which is the hole this
    item exists to close. This validator keeps the control that derives a
    clientless export and demands a refusal wired, non-optional and hard-needed
    by promotion, for exactly the lanes the production allowlist enables. Excluded
    lanes are deliberately NOT required: a control on them would exercise the
    probe's skip path rather than its refusal path.
    """
    template = merged.get(WORKER_SSH_CONTROL_TEMPLATE)
    if not isinstance(template, dict):
        errors.append(f"{WORKER_SSH_CONTROL_TEMPLATE} template missing")
        return
    if template.get("image", {}).get("name") != merged.get(
        ".worker-ssh-probe", {}
    ).get("image", {}).get("name"):
        errors.append(f"{WORKER_SSH_CONTROL_TEMPLATE} must use the same image as the probe")
    if template.get("tags") != [WORKER_SSH_PROBE_RUNNER]:
        errors.append(f"{WORKER_SSH_CONTROL_TEMPLATE} must use the container-build runner")
    if template.get("stage") != WORKER_SSH_PROBE_STAGE:
        errors.append(f"{WORKER_SSH_CONTROL_TEMPLATE} must run in the containers stage")
    if template.get("interruptible") is not False or template.get("retry") != 0:
        errors.append(f"{WORKER_SSH_CONTROL_TEMPLATE} must be non-interruptible with retry: 0")
    if "allow_failure" in template and template["allow_failure"] is not False:
        errors.append(f"{WORKER_SSH_CONTROL_TEMPLATE} must never be optional")
    own = sorted(set(template) - WORKER_SSH_PROBE_EFFECTIVE_KEYS)
    if own:
        errors.append(f"{WORKER_SSH_CONTROL_TEMPLATE} must not set {own}")
    rules = template.get("rules")
    if not isinstance(rules, list) or len(rules) != 3 or rules[-1] != {"when": "never"}:
        errors.append(f"{WORKER_SSH_CONTROL_TEMPLATE} needs two protected rules and a final never")
    else:
        for rule, marker in zip(rules[:2], ("CI_COMMIT_TAG", "CI_COMMIT_BRANCH"), strict=True):
            condition = str(rule.get("if", ""))
            if (
                rule.get("when") != "on_success"
                or rule.get("allow_failure") is not False
                or marker not in condition
                or 'CI_COMMIT_REF_PROTECTED == "true"' not in condition
                or 'CI_PIPELINE_SOURCE == "push"' not in condition
            ):
                errors.append(f"{WORKER_SSH_CONTROL_TEMPLATE} has an unsafe {marker} rule")
    script = template.get("script")
    if not isinstance(script, list) or len(script) < 3:
        errors.append(
            f"{WORKER_SSH_CONTROL_TEMPLATE} script must carry the guard, the env "
            "load and the control"
        )
    else:
        tokens = WORKER_SSH_PROBE_GUARD_TOKENS
        if any(token not in script[0] for token in tokens):
            errors.append(
                f"{WORKER_SSH_CONTROL_TEMPLATE} script guard drifted from its pinned checks"
            )
        if script[1] != "set -a; . ./worker-image.env; set +a":
            errors.append(
                f"{WORKER_SSH_CONTROL_TEMPLATE} must source worker-image.env like the probe"
            )
        if script[2:] != [WORKER_SSH_CONTROL_SCRIPT]:
            errors.append(
                f"{WORKER_SSH_CONTROL_TEMPLATE} must run {WORKER_SSH_CONTROL_SCRIPT}"
            )

    enabled = worker_ssh_agent_lanes()
    if not enabled:
        errors.append(
            f"worker_ssh_agent_lanes could not be read; the {WORKER_SSH_CONTROL_TEMPLATE} "
            "lane set is unverifiable"
        )
    controlled = {
        name[len("worker-"):-len("-ssh-negative-control")]
        for name, job in merged.items()
        if isinstance(job, dict)
        and extends_template(job, WORKER_SSH_CONTROL_TEMPLATE)
        and name.startswith("worker-")
        and name.endswith("-ssh-negative-control")
    }
    for lane in enabled:
        if lane not in controlled:
            errors.append(
                f"lane {lane} receives SSH_AUTH_SOCK but has no "
                f"worker-{lane}-ssh-negative-control job; the gate has never been "
                "observed to fail (WI#1097 acceptance item 3)"
            )
    # A control job that survives with the wrong lane or the wrong artifacts
    # would probe an image the lane does not ship, so each job is pinned to its
    # own lane and its own candidate exactly as the probe jobs are.
    for lane in enabled:
        name = f"worker-{lane}-ssh-negative-control"
        job = merged.get(name)
        if not isinstance(job, dict):
            continue
        own = sorted(set(job) - WORKER_SSH_PROBE_JOB_KEYS)
        if own:
            errors.append(
                f"{name} must not set job keys {own}; only extends, needs and "
                "variables may differ from the template"
            )
        if job.get("extends") not in (WORKER_SSH_CONTROL_TEMPLATE, [WORKER_SSH_CONTROL_TEMPLATE]):
            errors.append(f"{name} must extend exactly {WORKER_SSH_CONTROL_TEMPLATE}")
        if job.get("variables") != {"WORKER_LANE": lane}:
            errors.append(f"{name} must set exactly WORKER_LANE={lane}")
        if job.get("needs") != [{"job": f"worker-{lane}-candidate", "artifacts": True}]:
            errors.append(f"{name} must download its exact candidate artifacts")
    control_script = ROOT / ".gitlab/scripts/negative-control-worker-ssh-client.py"
    if not control_script.is_file():
        errors.append(".gitlab/scripts/negative-control-worker-ssh-client.py is missing")
    else:
        source = control_script.read_text(encoding="utf-8")
        for fragment in ("worker_ssh_agent_lanes", "check_archive"):
            if fragment not in source:
                errors.append(
                    f"negative-control-worker-ssh-client.py must read its lane set from "
                    f"{fragment} and run the probe's own check_archive"
                )


def validate_worker_publication(merged: dict, errors: list[str]) -> None:
    candidate = merged.get(".worker-candidate", {})
    promotion = merged.get(".worker-promotion", {})
    if candidate.get("interruptible") is not False or promotion.get("interruptible") is not False:
        errors.append("worker candidate and promotion templates must be non-interruptible")
    if candidate.get("retry") != 0 or promotion.get("retry") != 0:
        errors.append("worker publication must not retry after a timeout or partial push")
    if candidate.get("needs") != []:
        errors.append("worker candidates must bypass stage barriers with needs: []")
    for rule in candidate.get("rules", []):
        if rule.get("when") != "never" and rule.get("when") != "manual":
            errors.append("worker candidates must remain manual")
    for rule in merged.get(".worker-scan", {}).get("rules", []):
        if rule.get("when", "on_success") not in ("on_success", "never"):
            errors.append("worker scans must automatically follow their candidates")
    for template_name in (".worker-candidate", ".worker-scan", ".worker-promotion"):
        image = image_name(merged.get(template_name, {}).get("image"))
        if not image or VARIABLE_REF_PATTERN.search(image) or not IMAGE_PATTERN.search(image):
            errors.append(f"{template_name} must use a literal digest-pinned image")
    scan_script = "\n".join(merged.get(".worker-scan", {}).get("script", []))
    if ". ./worker-image.env" not in scan_script:
        errors.append("worker scan must reload candidate values from its artifact")
    scan_artifacts = merged.get(".worker-scan", {}).get("artifacts", {})
    if isinstance(scan_artifacts, dict):
        reports = scan_artifacts.get("reports", {})
        if not isinstance(reports, dict) or "container_scanning" not in reports:
            errors.append("worker scan must emit a container_scanning report")
        elif "gl-container-scanning-report.json" not in str(reports.get("container_scanning", "")):
            errors.append("worker scan container_scanning report path is unexpected")
    else:
        errors.append("worker scan must declare artifacts with a container_scanning report")
    promotion_helper = ROOT / ".gitlab/scripts/promote-worker-image.py"
    if not promotion_helper.is_file() or "candidate_metadata()" not in promotion_helper.read_text(
        encoding="utf-8"
    ):
        errors.append("worker promotion must load candidate values from its artifact")
    build_helper = ROOT / ".gitlab/scripts/build-worker-image.sh"
    if not build_helper.is_file():
        errors.append("worker candidate helper is missing")
    else:
        helper_text = build_helper.read_text(encoding="utf-8")
        for fragment in (
            "--no-cache",
            "rewrite-timestamp=true",
            "WORKER_REBUILD_DIGEST",
            "clean rebuild digest mismatch",
        ):
            if fragment not in helper_text:
                errors.append(f"worker candidate helper lacks reproducibility control {fragment}")
    for worker_dir in ("pebble4lunarwing", "opencode4lunarwing", "opencode2.4lunarwing", "kimicode4lunarwing", "lunardepth4lunarwing"):
        dockerfile = (ROOT / worker_dir / "Dockerfile").read_text(encoding="utf-8")
        if "ARG SOURCE_REVISION" not in dockerfile or (
            'org.opencontainers.image.revision="${SOURCE_REVISION}"' not in dockerfile
        ):
            errors.append(f"{worker_dir}/Dockerfile must label the injected source revision")

    for template_name in (".worker-candidate", ".worker-scan", ".worker-promotion"):
        template = merged.get(template_name, {})
        rules = template.get("rules", []) if isinstance(template, dict) else []
        active_rules = [
            rule
            for rule in rules
            if isinstance(rule, dict) and rule.get("when") != "never"
        ]
        if not active_rules or any(
            "CI_COMMIT_REF_PROTECTED" not in str(rule.get("if", ""))
            or 'CI_PIPELINE_SOURCE == "push"' not in str(rule.get("if", ""))
            for rule in active_rules
        ):
            errors.append(f"{template_name} exposes a non-push or unprotected rule")

    for worker in WORKER_NAMES:
        candidate_name = f"worker-{worker}-candidate"
        scan_name = f"worker-{worker}-scan"
        promotion_name = f"worker-{worker}-promote"
        promotion_job = merged.get(promotion_name, {})
        if not isinstance(promotion_job, dict) or not promotion_job.get("resource_group"):
            errors.append(f"{promotion_name} must serialize moving-tag publication")
        expected_tag = f"$CI_COMMIT_TAG-{worker}"
        if promotion_job.get("variables", {}).get("WORKER_PROMOTION_TAG") != expected_tag:
            errors.append(f"{promotion_name} must use unique tag {expected_tag}")
        needs = promotion_job.get("needs", []) if isinstance(promotion_job, dict) else []
        needed_jobs = {need.get("job") for need in needs if isinstance(need, dict)}
        # WI#425: the opencode2 promotion additionally requires the durable
        # out-of-band exposure-policy verification job.
        # WI#1128: every promotion additionally hard-needs its lane's
        # built-image ssh probe, so no lane can be published without the
        # capability check having run against the image that ships.
        probe_name = f"worker-{worker}-ssh-probe"
        expected_needs = {candidate_name, scan_name, probe_name}
        # WI#1097 acceptance item 3: a socket lane's promotion must also
        # hard-need the negative control, so no image is published while the
        # gate has never been observed to fail. Excluded lanes have no control
        # job and must not be asked for one.
        if worker in worker_ssh_agent_lanes():
            control_name = f"worker-{worker}-ssh-negative-control"
            expected_needs.add(control_name)
            if {"job": control_name, "artifacts": False} not in needs:
                errors.append(
                    f"{promotion_name} must hard-need the non-optional {control_name}"
                )
        if worker == "opencode2":
            expected_needs.add("worker-opencode2-exposure-verify")
            expected_needs.add("worker-buildkit-parser-policy-guard")
            if {"job": "worker-buildkit-parser-policy-guard", "artifacts": False} not in needs:
                errors.append("worker-opencode2-promote must hard-need the BuildKit parser guard")
        if worker == "lunardepth":
            expected_needs.update((
                "worker-lunardepth-exposure-verify",
                "worker-exposure-policy-guard",
                "worker-buildkit-parser-policy-guard",
            ))
            for required in ("worker-exposure-policy-guard", "worker-buildkit-parser-policy-guard"):
                if {"job": required, "artifacts": False} not in needs:
                    errors.append(f"worker-lunardepth-promote must hard-need {required}")
        if {"job": probe_name, "artifacts": False} not in needs:
            errors.append(f"{promotion_name} must hard-need the non-optional {probe_name}")
        if needed_jobs != expected_needs:
            errors.append(f"{promotion_name} must need its exact candidate and scan")
        if not extends_template(merged.get(candidate_name), ".worker-candidate"):
            errors.append(f"{candidate_name} must extend .worker-candidate")
        if not extends_template(merged.get(scan_name), ".worker-scan"):
            errors.append(f"{scan_name} must extend .worker-scan")
        if merged.get(scan_name, {}).get("needs") != [
            {"job": candidate_name, "artifacts": True}
        ]:
            errors.append(f"{scan_name} must download artifacts from its exact candidate")
    validate_opencode2_exposure_verify(merged, errors)
    validate_lunardepth_exposure_verify(merged, errors)
    validate_worker_ssh_probe(merged, errors)
    validate_worker_ssh_negative_control(merged, errors)


def validate_buildkit_parser_go_version(job: dict, errors: list[str]) -> None:
    """WI#500: keep this security gate's module and both toolchains in lockstep.

    A go directive normally sets only a minimum. This gate intentionally
    requires the exact patch version used by its reviewed, digest-pinned image.
    Read the bootstrap constant statically; never execute it during validation.
    """
    image = image_name(job.get("image"))
    match = re.fullmatch(
        r"docker\.io/library/golang:(\d+\.\d+\.\d+)-bookworm@sha256:[0-9a-f]{64}",
        image if isinstance(image, str) else "",
    )
    if match is None:
        errors.append("BuildKit parser Go version check requires a versioned, digest-pinned Go image")
        return
    version = match.group(1)
    sources = {}
    module_path = ".gitlab/go/dockerfile-parse/go.mod"
    bootstrap_path = ".gitlab/scripts/fetch-go-toolchain.py"
    for relative in (module_path, bootstrap_path):
        try:
            sources[relative] = (ROOT / relative).read_text(encoding="utf-8")
        except (OSError, UnicodeError) as error:
            errors.append(f"cannot read {relative} for the BuildKit parser Go version check: {error}")
    if len(sources) != 2:
        return

    declarations = [line.split("//", 1)[0].split() for line in sources[module_path].splitlines()]
    go_versions = [tokens[1:] for tokens in declarations if tokens[:1] == ["go"]]
    if go_versions != [[version]]:
        errors.append(
            f"{module_path} must declare exactly one 'go {version}' directive to match "
            f"worker-buildkit-parser-policy-guard's image; found {go_versions!r}"
        )
    try:
        bootstrap = ast.parse(sources[bootstrap_path], filename=bootstrap_path)
    except SyntaxError as error:
        errors.append(f"cannot parse {bootstrap_path} for the BuildKit parser Go version check: {error}")
        return
    bindings = [
        node for node in ast.walk(bootstrap)
        if isinstance(node, ast.Name) and node.id == "GO_VERSION" and isinstance(node.ctx, ast.Store)
    ]
    pins = [
        node.value.value for node in bootstrap.body
        if isinstance(node, ast.Assign) and len(node.targets) == 1
        and isinstance(node.targets[0], ast.Name) and node.targets[0].id == "GO_VERSION"
        and isinstance(node.value, ast.Constant) and isinstance(node.value.value, str)
    ]
    if len(bindings) != 1 or pins != [version]:
        errors.append(
            f"{bootstrap_path} must assign GO_VERSION exactly once to the literal {version!r} "
            "to match worker-buildkit-parser-policy-guard's image"
        )


def validate_buildkit_parser_guard(merged: dict, errors: list[str]) -> None:
    job = merged.get("worker-buildkit-parser-policy-guard")
    if not isinstance(job, dict):
        errors.append("worker-buildkit-parser-policy-guard is required")
        return
    validate_buildkit_parser_go_version(job, errors)
    expected = {
        "stage": "security",
        "needs": [],
        "image": {"name": "docker.io/library/golang:1.26.10-bookworm@sha256:632dff7351799a5a9954a48dc06670ade72ee44e8c351cdc0e5a57af2fea21af"},
        "tags": ["$CI_LINT_RUNNER_TAG"],
        "variables": {
            "GOTOOLCHAIN": "local",
            "GOFLAGS": "-mod=readonly",
            "GOPROXY": "https://proxy.golang.org",
            "GOSUMDB": "sum.golang.org",
        },
        "script": [
            "cd .gitlab/go/dockerfile-parse",
            'test -z "$(gofmt -l main.go main_test.go)"',
            "go test ./...",
            "go run . ../../../opencode2.4lunarwing/Dockerfile",
            "go run . ../../../lunardepth4lunarwing/Dockerfile",
        ],
    }
    for key, value in expected.items():
        if job.get(key) != value:
            errors.append(f"worker-buildkit-parser-policy-guard drifted at {key}")
    if not extends_template(job, ".full-validation-context"):
        errors.append("worker-buildkit-parser-policy-guard must remain a required validation job")
    effective = resolve_extends(job, merged)
    context = resolve_extends(merged.get(".full-validation-context"), merged)
    if effective.get(EXTENDS_TRUNCATED_KEY):
        errors.append("worker-buildkit-parser-policy-guard has a truncated extends chain")
    if effective.get("allow_failure"):
        errors.append("worker-buildkit-parser-policy-guard must not be optional")
    if effective.get("rules") != context.get("rules"):
        errors.append("worker-buildkit-parser-policy-guard must inherit the exact full-validation rules")
    if effective.get("when") is not None:
        errors.append("worker-buildkit-parser-policy-guard must not set a job-level when")
    if effective.get("before_script") is not None:
        errors.append("worker-buildkit-parser-policy-guard must not set before_script")


CI_CONFIG_BEFORE_SCRIPT = [
    "python3 -m pip install --no-deps PyYAML==6.0.3",
    "python3 .gitlab/scripts/fetch-go-toolchain.py /tmp/lunarwing-go",
    'export PATH="/tmp/lunarwing-go/go/bin:$PATH"',
]

# WI#738: with dot mode and a block-buffered stdout, a ci-config attempt that
# the runner limit cut off printed nothing between the Go downloads and its
# last breath, so the log could not name the test it was in (job 183172).
CI_CONFIG_DISCOVERY = "python3 -u -m unittest discover -v -s .gitlab/tests -p 'test_*.py'"


def validate_ci_config_go_bootstrap(merged: dict, errors: list[str]) -> None:
    job = merged.get("ci-config")
    if not isinstance(job, dict):
        errors.append("ci-config is required for the BuildKit parser fixtures")
        return
    if job.get("before_script") != CI_CONFIG_BEFORE_SCRIPT:
        errors.append("ci-config must run the pinned Go bootstrap before its parser fixtures")
    if CI_CONFIG_DISCOVERY not in (job.get("script") or []):
        errors.append(
            f"ci-config must run its discovery as {CI_CONFIG_DISCOVERY!r}: verbose, "
            "unbuffered output is what names a test when the job is cut off"
        )


def validate_test_shapes(merged: dict, errors: list[str]) -> None:
    validate_buildkit_parser_guard(merged, errors)
    validate_ci_config_go_bootstrap(merged, errors)
    # Host-side runner limits control compile concurrency. A resource group
    # here would serialize independent hosts across all project pipelines.
    for name, job in merged.items():
        if (name.startswith("rust-") or name == "cavepony-wasm") and isinstance(job, dict):
            if job.get("resource_group"):
                errors.append(f"{name} must use runner concurrency, not a project resource lock")
    expected = {
        "rust-check-postgres": ("--tests", "--features postgres"),
        "rust-check-libsql": ("--tests", "--features libsql"),
        # WI#1074: the KEX wire proofs were implemented but in no job's
        # --test list, so nothing compiled or ran them. The sshd bootstrap
        # is part of the shape: without it ssh_kex_policy self-skips.
        "rust-test-kex-policy": (
            "--test tls_kex_policy",
            "--test tls_kex_reqwest",
            "--test ssh_kex_policy",
            "install-ssh-kex-test-server.sh",
        ),
        "rust-test-postgres-integration": (
            "--features postgres,integration",
            "--test workspace_integration",
            # WI#370: the job_events FK semantics the cron retention sweep
            # depends on must run against real PostgreSQL, not only the
            # libSQL lane where the generic target is auto-discovered.
            "--test postgres_cron_retention",
            "--test postgres_history_pagination",
            "--test job_estimate_postgres",
            "--test kawarimi_import_index_consistency_postgres",
            # WI#1083: the PostgreSQL TLS KEX wire proof self-skipped through
            # the whole job. The bootstrap installs the PG 18 server (and the
            # unprivileged account `initdb` requires); the harness now fails
            # instead of skipping, so both must stay in the job.
            "install-pg-tls-kex-test-server.sh",
            "--test db_tls_kex_policy",
        ),
    }
    for job_name, fragments in expected.items():
        job = merged.get(job_name, {})
        script = job.get("script", []) if isinstance(job, dict) else []
        commands = "\n".join(script if isinstance(script, list) else [str(script)])
        if any(fragment not in commands for fragment in fragments):
            errors.append(f"{job_name} does not enforce its required backend test shape")

    cavepony_script = merged.get("cavepony-wasm", {}).get("script", [])
    if not any(
        isinstance(command, str) and all(fragment in command for fragment in (
            "cargo-ci.sh build", "--locked", "--release", "--target wasm32-wasip2",
            "--manifest-path tools-src/cavepony/Cargo.toml",
        )) for command in cavepony_script
    ):
        errors.append("cavepony-wasm must build its committed WASM source with --locked")

    junit_jobs = {
        "python-unit": ("junit-python.xml", ".gitlab/scripts/python_tests.py"),
        "shell-harnesses": ("junit-shell.xml", ".gitlab/scripts/shell-harnesses-junit.sh"),
    }
    for job_name, (report, script_fragment) in junit_jobs.items():
        job = merged.get(job_name, {})
        if not isinstance(job, dict):
            errors.append(f"{job_name} job missing")
            continue
        commands = "\n".join(job.get("script", []))
        if script_fragment not in commands:
            errors.append(f"{job_name} must run {script_fragment}")
        artifacts = job.get("artifacts", {})
        reports = artifacts.get("reports", {}) if isinstance(artifacts, dict) else {}
        if not isinstance(reports, dict) or reports.get("junit") != report:
            errors.append(f"{job_name} must report junit artifact {report}")


def validate_cargo_deny_gate(merged: dict, errors: list[str]) -> None:
    """The cargo-deny job must run unvendored so yanked = "deny" is enforced.

    cargo-deny resolves the crates.io index only when it is not run from
    inside ic/, whose .cargo/config.toml source-replaces crates.io with
    vendor/. From ic/ every crate degrades to warning[index-failure] and the
    check silently passes (pipeline 4811 also lost its verdict to the 4 MB
    trace cap those diagnostics caused). Require the wrapper script, and
    forbid the vendored-context invocations inside it.
    """
    job = merged.get("cargo-deny", {})
    script = job.get("script", []) if isinstance(job, dict) else []
    commands = script if isinstance(script, list) else [str(script)]
    if not any(
        isinstance(command, str) and "cargo-deny-check.sh" in command
        for command in commands
    ):
        errors.append(
            "cargo-deny must invoke .gitlab/scripts/cargo-deny-check.sh "
            "(unvendored context) instead of cargo-ci.sh deny check"
        )

    wrapper = ROOT / ".gitlab" / "scripts" / "cargo-deny-check.sh"
    try:
        text = wrapper.read_text(encoding="utf-8")
    except OSError as error:
        errors.append(f"cannot read cargo-deny wrapper: {error}")
        return
    required_fragments = (
        "--manifest-path",
        "--hide-inclusion-graph",
        "--workspace --all-features",
        'grep -q "index-failure"',
        "advisory-db commit",
    )
    for fragment in required_fragments:
        if fragment not in text:
            errors.append(f"cargo-deny-check.sh lost its {fragment} guard")


# MR !1665 review IF-1: the release audit's advisory gates. Each must
# exist, carry exactly .full-validation-context's rules and the pinned
# runner tag, and set no job-level `when` — one rule-level
# `allow_failure: true` (GitLab's documented rules:allow_failure), a
# `rules: [{when: never}]` replacement, or a retag makes a gate optional,
# unreachable, or rerouted while every script pin stays green.
ADVISORY_GATE_JOBS = (
    "cargo-deny",
    "satellite-advisory-sweep",
    "lockfile-only-advisory-guard",
    "default-graph-advisory-guard",
)

# Run-135 IP-1 (MR !1680 review): a gate that never runs its checker is as
# optional as an allow_failure one. `exit 0` before the wrapper (job or
# template before_script, or the script itself), `|| true`, or an echoed
# wrapper name all kept the mention-only pins green, so each gate's effective
# script and bootstrap are pinned exactly and only these keys may survive
# extends resolution. A deliberate change edits these tuples in the same
# commit.
ADVISORY_GATE_SCRIPTS = {
    "cargo-deny": [
        "bash .gitlab/scripts/install-cargo-deny.sh",
        "bash .gitlab/scripts/cargo-deny-check.sh",
    ],
    "satellite-advisory-sweep": [
        "bash .gitlab/scripts/install-cargo-deny.sh",
        "bash .gitlab/scripts/install-cargo-audit.sh",
        "bash .gitlab/scripts/check-satellite-advisories.sh",
    ],
    "lockfile-only-advisory-guard": [
        "bash .gitlab/scripts/check-lockfile-only-advisories.sh",
    ],
    "default-graph-advisory-guard": [
        "bash .gitlab/scripts/check-default-graph-advisories.sh",
    ],
}
ADVISORY_GATE_BEFORE_SCRIPT = [
    'df -h "$CI_PROJECT_DIR"',
    "bash .gitlab/scripts/bootstrap-rust.sh",
    'bash .gitlab/scripts/bootstrap-sccache.sh || { rc=$?; [ "$rc" -eq 75 ] || exit "$rc"; source .gitlab/scripts/disable-sccache.sh; }',
]
ADVISORY_GATE_EFFECTIVE_KEYS = frozenset({
    "after_script", "before_script", "cache", "image", "needs", "rules",
    "script", "stage", "tags",
})

# Run-137 IU-1: artifacts can replace checkers or supply dotenv variables
# outside GLOBAL_VARIABLE_ALLOWLIST. Pin the allowed inputs as well as keys:
# no upstream artifacts or dotenv, exactly the Rust image and pull-only caches.
ADVISORY_GATE_PINNED_VALUES = {
    "image": {"name": "$CI_RUST_IMAGE"},
    "needs": [{"job": "cargo-metadata", "artifacts": False}],
    "cache": [
        {
            "key": {"prefix": "rust-1.96.1-dependencies", "files": ["ic/Cargo.lock"]},
            "paths": [
                ".ci-cache/cargo/registry/index/",
                ".ci-cache/cargo/registry/cache/",
                ".ci-cache/cargo/git/db/",
            ],
            "policy": "pull",
        },
        {
            "key": "rust-1.96.1-sccache",
            "paths": [".ci-cache/bin/", ".ci-cache/sccache/"],
            "policy": "pull",
        },
    ],
}


def validate_advisory_gates_not_optional(merged: dict, errors: list[str]) -> None:
    """The release audit's advisory gates must not be allowed to fail.

    MR !1658 review IA-9: a root-file (or direct) job-level
    `allow_failure: true` turns a red advisory gate advisory-only with a
    one-line diff, and the gates' own script pins here do not notice.
    MR !1665 review IF-1: the same holds one level down — a rule-level
    `allow_failure`, a replaced rules list (even `rules: [{when: never}]`),
    a job-level `when`, or a missing job each leaves the guard green while
    the gate cannot block, so each gate must exist and its extends-resolved
    rules must be exactly .full-validation-context's. The template's own
    rules may carry only `if` (plus the final `when: never`), so the
    equality check cannot inherit a hollowed-out template. The resolved
    tags must be exactly ['$CI_RUST_RUNNER_TAG'] (IF-2): a retagged gate
    runs on an unpinned runner. Any
    non-false allow_failure value (including the exit_codes hash form)
    counts.

    MR !1665 review IF-2: the EXPECTED_RUNNER_TAGS pin in
    validate_lane_environment_routes covers only the merged top-level
    value; a job-level (or rule-level) `variables:` entry overrides it for
    that job and reroutes the pinned jobs while the top-level pin stays
    green, so no job may name a runner tag variable in any variables
    scope.

    MR !1680 review IP-1 (run-135): a gate that never runs its checker is
    as optional as an allow_failure one, and the checks above did not see
    it — `exit 0` as the first script line or in the job's (or the shared
    .rust-job template's) before_script, `|| true` on the wrapper, or an
    `echo` of the wrapper name all kept the mention-only pins green. Each
    gate's effective script and bootstrap are therefore pinned exactly
    (ADVISORY_GATE_SCRIPTS / ADVISORY_GATE_BEFORE_SCRIPT), and only
    ADVISORY_GATE_EFFECTIVE_KEYS may survive extends resolution —
    job-level variables, hooks, inherit, parallel or timeout can hollow
    out a gate just as well."""
    template = resolve_extends(merged.get(".full-validation-context"), merged)
    template_rules = template.get("rules")
    if not isinstance(template_rules, list) or not template_rules:
        errors.append(".full-validation-context must define rules")
        template_rules = None
    else:
        for rule in template_rules:
            if not isinstance(rule, dict) or not (
                set(rule) == {"if"} or rule == {"when": "never"}
            ):
                errors.append(
                    ".full-validation-context rules may carry only `if` (and a "
                    f"final `when: never`): {rule!r}"
                )
    for job_name in ADVISORY_GATE_JOBS:
        job = merged.get(job_name)
        if not isinstance(job, dict):
            errors.append(
                f"{job_name} is missing; every release-audit advisory gate "
                "must exist"
            )
            continue
        effective = resolve_extends(job, merged)
        if effective.get("allow_failure"):
            errors.append(
                f"{job_name} must not set allow_failure; an advisory gate whose "
                "failure is optional cannot gate the release audit"
            )
        if "when" in effective:
            errors.append(f"{job_name} must not set a job-level when")
        if template_rules is not None and effective.get("rules") != template_rules:
            errors.append(
                f"{job_name} rules must be exactly .full-validation-context's "
                "(no rule-level allow_failure, when or variables)"
            )
        if effective.get("tags") != ["$CI_RUST_RUNNER_TAG"]:
            errors.append(f"{job_name} tags must be exactly ['$CI_RUST_RUNNER_TAG']")
        if effective.get("script") != ADVISORY_GATE_SCRIPTS[job_name]:
            errors.append(
                f"{job_name} script must be exactly {ADVISORY_GATE_SCRIPTS[job_name]!r}"
            )
        if effective.get("before_script") != ADVISORY_GATE_BEFORE_SCRIPT:
            errors.append(
                f"{job_name} before_script must be exactly the pinned .rust-job "
                f"bootstrap {ADVISORY_GATE_BEFORE_SCRIPT!r}"
            )
        for key, expected in ADVISORY_GATE_PINNED_VALUES.items():
            if effective.get(key) != expected:
                errors.append(f"{job_name} {key} must be exactly {expected!r}")
        unexpected = sorted(set(effective) - ADVISORY_GATE_EFFECTIVE_KEYS)
        if unexpected:
            errors.append(
                f"{job_name} must not carry job keys {unexpected}; variables, "
                "hooks, inherit, parallel or timeout can hollow out a gate"
            )
    for job_name, job in merged.items():  # IF-2: runner-tag variables at job or rule level
        if not isinstance(job, dict) or job_name.startswith("."):
            continue
        effective = resolve_extends(job, merged)
        scopes = [effective.get("variables")]
        rules = effective.get("rules")
        if isinstance(rules, list):
            scopes.extend(rule.get("variables") for rule in rules if isinstance(rule, dict))
        for scope in scopes:
            if isinstance(scope, dict) and any(
                name in EXPECTED_RUNNER_TAGS for name in scope
            ):
                errors.append(
                    f"{job_name} must not override a runner tag variable; "
                    "EXPECTED_RUNNER_TAGS pins the routing for every job"
                )
                break


# WI#363 (offline half only, per the 2026-10-20 scope decision): the
# accepted-advisory list in ic/deny.toml relies on two facts no gate used to
# check — every ignore reason must name a clearing owner (the 2.1.5.0 reasons
# named WI#304/#305/#306, closed without the migrations landing, and nobody
# noticed until a review), and every repo-relative path the policy and its
# audit trail cite must still exist (release moves broke this link class once
# — MR !1505 review CP-8). Owner liveness (whether a named owner is still
# open) is deliberately out of scope: every owner the accepted advisories cite
# was closed with the chains still locked, so an online owner gate could only
# run failed-allowed; owner liveness stays a review and release-notes concern,
# not a CI gate.
#
# WI#779 (2026-11-21): the owner token must name a tracked document, not a
# work item. Four owners the acceptances cited (WI#367, WI#418, WI#749,
# WI#781) were closed while their pins stayed locked, and WI#418's own
# decision record set the rule they broke — a closed work item cannot own a
# standing acceptance. A document has no closure event, so the doc-only form
# removes the liveness question instead of polling it: the guard requires the
# owner path to resolve inside the checkout and the document to name the
# advisory ID it owns. A deleted, renamed or silently split decision record
# then fails offline. The model is described in
# docs/ops/v2.2.2.0_STANDING_ADVISORY_OWNERS.md.
DENY_DOC_OWNER_PATTERN = re.compile(
    r"clearing owner:?\s*([A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)+\.md)\b",
    re.IGNORECASE,
)
DENY_WI_PATTERN = re.compile(r"WI#\d+")
DENY_URL_PATTERN = re.compile(r"https?://\S+")
DENY_PATH_TOKEN_PATTERN = re.compile(r"[A-Za-z0-9_.][A-Za-z0-9_./-]*")
README_DENY_GUARD_BEGIN = "<!-- deny-toml-guard-section:begin -->"
README_DENY_GUARD_END = "<!-- deny-toml-guard-section:end -->"


def collect_tracked_paths() -> set[str] | None:
    """The tracked-file truth for citation checks (`git ls-files`): a glob
    would also see untracked scratch files in a dirty checkout. Returns None
    when there is no git binary at all (the ci-config lint image ships
    none); the caller then falls back to checkout existence, which is the
    same truth in CI because the runner checks out a clean tree."""
    try:
        result = subprocess.run(
            ["git", "ls-files"], cwd=ROOT, capture_output=True, text=True, check=False
        )
    except FileNotFoundError:
        return None
    if result.returncode != 0:
        raise RuntimeError(f"git ls-files failed: {result.stderr.strip()}")
    return set(result.stdout.splitlines())


def extract_repo_paths(text: str, top_levels: set[str]) -> set[str]:
    """Repo-relative path citations in free text.

    A token must contain at least one `/` and its first segment must be a
    tracked top-level entry — the gate skips prose fragments such as
    `opencode/opencode2/pebble` or `2026-0098/0099`. Bare filenames
    (`Cargo.lock`) are not repo-relative paths and are out of scope (a
    documented limit). `file:line` anchors resolve to their path part because
    `:` is outside the token alphabet; anchor-exact checking is a WI#363
    follow-up.
    """
    paths = set()
    for match in DENY_PATH_TOKEN_PATTERN.finditer(DENY_URL_PATTERN.sub(" ", text)):
        token = match.group(0).rstrip("./")
        if "/" not in token:
            continue
        if token.split("/", 1)[0] in top_levels:
            paths.add(token)
    return paths


def check_cited_paths(
    label: str, text: str, tracked: set[str] | None, top_levels: set[str], errors: list[str]
) -> None:
    for path in sorted(extract_repo_paths(text, top_levels)):
        if tracked is None:
            # git ls-files never lists `..` segments or paths beneath a
            # directory symlink (it lists the link itself), so neither may
            # the fallback, and a citation must also stay inside the
            # checkout to count as present (run-157 KF-1, run-161 KN-2).
            # A symlink at the final component is fine: git lists leaf
            # symlinks, so the walk stops before the last part.
            candidate = ROOT / path
            parts = pathlib.PurePosixPath(path).parts
            present = (
                ".." not in parts
                and not any(
                    ROOT.joinpath(*parts[:i]).is_symlink()
                    for i in range(1, len(parts))
                )
                and candidate.exists()
                and candidate.resolve().is_relative_to(ROOT.resolve())
            )
        else:
            present = path in tracked or any(
                entry.startswith(path + "/") for entry in tracked
            )
        if present:
            continue
        where = (
            "present in the checkout"
            if tracked is None
            else "a tracked path (git ls-files)"
        )
        errors.append(
            f"{label} cites {path}, which is not {where}; fix or remove the citation"
        )


def check_deny_owner_document(
    label: str, owner_path: str, advisory_id: str | None, errors: list[str]
) -> None:
    """WI#779: a doc-only clearing owner must exist and list its advisory.

    The owner token is a repo-relative `.md` path (tracked-ness is checked
    separately by `check_cited_paths`). The document must resolve inside the
    checkout and list the accepted advisory as the first cell of a table row,
    so a decision record that is deleted, renamed, moved or stops covering an
    entry fails this guard instead of silently owning it. A mention anywhere
    else (prose, a history table's later cell) does not count: the record's
    own superseded-owner table names several IDs in full (WI#779 review
    AIO-1).
    """
    parts = pathlib.PurePosixPath(owner_path).parts
    candidate = ROOT / owner_path
    if ".." in parts or not candidate.resolve().is_relative_to(ROOT.resolve()):
        errors.append(
            f"ic/deny.toml {label} clearing owner {owner_path} must resolve "
            "inside the checkout"
        )
        return
    try:
        text = candidate.read_text(encoding="utf-8")
    except OSError as error:
        errors.append(
            f"ic/deny.toml {label} clearing owner {owner_path} cannot be read "
            f"({error}); a doc-only owner must be a tracked decision record"
        )
        return
    row = re.compile(rf"^\|\s*{re.escape(advisory_id or '')}\s*\|", re.MULTILINE)
    if advisory_id is not None and not row.search(text):
        errors.append(
            f"ic/deny.toml {label} clearing owner {owner_path} does not list "
            f"{advisory_id} as the first cell of a table row; the owner record "
            "must list every advisory it owns"
        )


def validate_deny_toml_advisories(errors: list[str], tracked: set[str] | None = None) -> None:
    """WI#363 offline guard: deny.toml reasons name an owner; cited paths exist.

    Every [advisories].ignore entry must be a table whose non-empty reason
    names a work item AND a doc-only clearing owner — `clearing owner
    <repo-relative>.md`, per WI#779. A reason naming only a `clearing owner
    WI#N` is refused because a closed work item cannot own a standing
    acceptance, and the four owners the acceptances cited (WI#367, WI#418,
    WI#749, WI#781) were closed with the pins still locked. The named
    document must resolve inside the checkout and list the entry's advisory
    ID as the first cell of a table row. Every repo-relative path cited anywhere in ic/deny.toml (comments and
    reason strings) and in the marker-delimited cargo-deny section of
    .gitlab/README.md must be a tracked path. The tracked-file truth comes
    from `git ls-files`; in an image without a git binary (the ci-config lint
    image ships none) it falls back to checkout existence, restricted to
    citations git mode could list: no `..` segments, no path components
    beneath a directory symlink (git lists the link itself, never the paths
    beneath it — a symlink at the final component is fine because git lists
    leaf symlinks), and no symlink escapes out of the checkout — the same
    truth in CI because the runner checks out a clean tree.
    """
    deny_path = ROOT / "ic" / "deny.toml"
    try:
        deny_text = deny_path.read_text(encoding="utf-8")
    except OSError as error:
        errors.append(f"cannot read ic/deny.toml: {error}")
        return
    try:
        deny = tomllib.loads(deny_text)
    except tomllib.TOMLDecodeError as error:
        errors.append(f"ic/deny.toml does not parse: {error}")
        return
    ignore = deny.get("advisories", {}).get("ignore")
    if not isinstance(ignore, list):
        errors.append("ic/deny.toml [advisories].ignore must be a list")
        ignore = []
    for index, entry in enumerate(ignore):
        if not isinstance(entry, dict):
            errors.append(
                f"ic/deny.toml advisories.ignore entry {index} must be a table "
                "with id and reason"
            )
            continue
        entry_id = entry.get("id")
        label = entry_id if isinstance(entry_id, str) and entry_id else f"entry {index}"
        reason = entry.get("reason")
        if not isinstance(reason, str) or not reason.strip():
            errors.append(
                f"ic/deny.toml {label} has no reason; every accepted advisory "
                "must name a clearing owner work item"
            )
            continue
        if not DENY_WI_PATTERN.search(reason):
            errors.append(f"ic/deny.toml {label} reason names no WI#N work item")
        owner = DENY_DOC_OWNER_PATTERN.search(reason)
        if owner is None:
            errors.append(
                f"ic/deny.toml {label} reason names no 'clearing owner "
                "<repo-relative>.md' document (WI#779 doc-only owner model); "
                "a work item cannot own a standing acceptance"
            )
        else:
            advisory_id = entry_id if isinstance(entry_id, str) and entry_id else None
            check_deny_owner_document(label, owner.group(1), advisory_id, errors)

    readme_path = ROOT / ".gitlab" / "README.md"
    try:
        readme_text = readme_path.read_text(encoding="utf-8")
    except OSError as error:
        errors.append(f"cannot read .gitlab/README.md: {error}")
        return
    begin = readme_text.find(README_DENY_GUARD_BEGIN)
    end = readme_text.find(README_DENY_GUARD_END)
    if (
        readme_text.count(README_DENY_GUARD_BEGIN) != 1
        or readme_text.count(README_DENY_GUARD_END) != 1
        or begin > end
    ):
        errors.append(
            ".gitlab/README.md must delimit its cargo-deny section with exactly "
            f"one {README_DENY_GUARD_BEGIN} / {README_DENY_GUARD_END} marker pair"
        )
        return
    section = readme_text[begin + len(README_DENY_GUARD_BEGIN):end]

    if tracked is None:
        try:
            tracked = collect_tracked_paths()
        except RuntimeError as error:
            errors.append(str(error))
            return
    if tracked is None:
        top_levels = {entry.name for entry in ROOT.iterdir() if entry.name != ".git"}
    else:
        top_levels = {entry.split("/", 1)[0] for entry in tracked}
    check_cited_paths("ic/deny.toml", deny_text, tracked, top_levels, errors)
    check_cited_paths(
        ".gitlab/README.md cargo-deny section", section, tracked, top_levels, errors
    )


def validate_satellite_advisory_sweep(merged: dict, errors: list[str]) -> None:
    """The satellite sweep keeps the release audit reproducible (A5).

    MR !1371 review: the audit's "every committed lockfile is clean" claim
    was produced by an uncommitted evaluator. The committed sweep script
    plus this wiring assertion make the claim a CI gate instead. WI#626
    extends that gate to the manifest-less Pebble override through cargo-audit,
    using cargo-deny's existing advisory checkout without another fetch.
    WI#1044 adds the cached-db retry for a failed advisory-db fetch.
    """
    job = merged.get("satellite-advisory-sweep", {})
    script = job.get("script", []) if isinstance(job, dict) else []
    commands = script if isinstance(script, list) else [str(script)]
    if not any(
        isinstance(command, str) and "check-satellite-advisories.sh" in command
        for command in commands
    ):
        errors.append(
            "satellite-advisory-sweep must invoke "
            ".gitlab/scripts/check-satellite-advisories.sh"
        )

    wrapper = ROOT / ".gitlab" / "scripts" / "check-satellite-advisories.sh"
    try:
        text = wrapper.read_text(encoding="utf-8")
    except OSError as error:
        errors.append(f"cannot read satellite advisory sweep: {error}")
        return
    required_fragments = (
        "ls-files",
        "ic/deny.toml",
        "--workspace --all-features",
        "check advisories bans",
        "pebble4lunarwing/upstream/Cargo.lock",
        '"$audit_bin" audit',
        '--file "$repo_root/$override_lock"',
        '--db "$db_dir"',
        "--no-fetch --stale",
        "-D unsound -D yanked",
        "expected exactly one advisory database",
        "couldn't check if the package is yanked",
        "couldn't open crates.io index",
        # WI#1044: a github.com outage during the advisory-db fetch must fall
        # back to the cached db (labelled), not red the root.
        "failed to fetch advisory database",
        '"${deny_extra[@]}"',
        "advisory-db fetch failed; retrying offline against the cached db",
        "audited against the cached db: fetch failed",
        "root(s) audited against the cached db only",
    )
    for fragment in required_fragments:
        if fragment not in text:
            errors.append(f"check-satellite-advisories.sh lost its {fragment} guard")


def merge_ci_hashes(base: dict, overlay: dict) -> dict:
    """GitLab `extends` merge step: hashes merge key-wise, arrays and
    scalars are replaced, and the overlay wins on conflicts ("keys from the
    last member always override anything defined on other levels")."""
    merged = dict(base)
    for key, value in overlay.items():
        existing = merged.get(key)
        if isinstance(existing, dict) and isinstance(value, dict):
            merged[key] = merge_ci_hashes(existing, value)
        else:
            merged[key] = value
    return merged


# MR !1647 review HP-2/HN-3: the depth budget must fail CLOSED. Truncation
# used to keep whatever keys were visible at the budget, so a gating key on
# a parent deeper than the budget (or hidden by a cycle) passed silently;
# truncation now marks the result with a sentinel key that the lane gates
# refuse. The budget exceeds any legitimate chain depth.
EXTENDS_DEPTH_BUDGET = 11
EXTENDS_TRUNCATED_KEY = "extends_truncated"


def resolve_extends(
    job: object, merged: dict, depth: int = EXTENDS_DEPTH_BUDGET
) -> dict:
    """Resolve a job's `extends` chain with GitLab merge semantics.

    MR !1627 review HE-1 (R4): a lane extending `.observational-job`
    inherits `allow_failure: true` and runs but cannot gate, so the
    validator must see the EFFECTIVE job, not the literal one. Parents are
    applied in list order so the last listed parent wins on conflicts, and
    the job's own keys win overall. The depth budget terminates cyclic or
    over-long extends chains; a truncated resolution carries the
    EXTENDS_TRUNCATED_KEY sentinel (propagated up through the merge) so the
    lane gates refuse the job instead of certifying only the keys visible
    at truncation (MR !1647 review HP-2/HN-3).
    """
    if not isinstance(job, dict):
        return {}
    own = {key: value for key, value in job.items() if key != "extends"}
    extends = job.get("extends")
    if isinstance(extends, str):
        names = [extends]
    elif isinstance(extends, list):
        names = [name for name in extends if isinstance(name, str)]
    else:
        names = []
    if not names:
        return own
    if depth <= 0:
        return {**own, EXTENDS_TRUNCATED_KEY: True}
    inherited: dict = {}
    for name in names:
        parent = resolve_extends(merged.get(name), merged, depth - 1)
        inherited = merge_ci_hashes(inherited, parent)
    return merge_ci_hashes(inherited, own)


AUTOMATIC_WHEN = (None, "on_success", "always")


def mr_rule_is_exact(condition: object) -> bool:
    """True when `condition` is exactly the canonical MR predicate.

    MR !1644 review HN-1: the previous squash-and-compare deleted every
    whitespace character, including inside the quoted literal, so
    `"merge_request_event "` (trailing space) and `"merge_request _event"`
    passed while GitLab compares the literal exactly — on MR pipelines that
    rule never matches and the trailing `when: never` silently drops the
    lane. Compare the operands instead: spaces/tabs AROUND the tokens and
    either quote style are formatting; anything inside the quotes is
    literal.
    """
    if not isinstance(condition, str):
        return False
    lhs, sep, rhs = condition.partition("==")
    blank = " " + chr(9)
    return (
        sep == "=="
        and lhs.strip(blank) == "$CI_PIPELINE_SOURCE"
        and rhs.strip(blank) in ('"merge_request_event"', "'merge_request_event'")
    )


def lane_runs_on_merge_requests(job: object, merged: dict) -> bool:
    """Exact-predicate first-rule gate for the MR pipeline case.

    MR !1618 review GV-1 walked the rules in order but still matched the
    `if` by substring; MR !1627 review HE-1 showed eight further shapes
    pass on the real tree while the lane cannot gate MRs: a job-level
    `when: manual` (R1), a catch-all shadow rule placed first via
    `if: $CI_PIPELINE_SOURCE`, `exists:`, or `changes:` (R2), an inverted
    (`!=`) or `&&`-narrowed MR predicate (R3), and `extends:
    .observational-job` inheriting `allow_failure: true` (R4). GitLab's
    first match wins, so the lane gates MRs exactly when the FIRST rule
    matches MR pipelines and runs them automatically. After resolving
    `extends`, require: no job-level `allow_failure`, no non-automatic
    job-level `when`, no `only`/`except`, no non-empty `needs`, and a
    first rule whose keys are only `if`/`when`/`allow_failure`, whose `if`
    is exactly the canonical MR predicate (operand-exact per MR !1644
    review HN-1: only whitespace around the tokens and the quote style may
    vary), and which runs automatically without rule-level allow_failure.
    An extends chain exceeding the depth budget carries the
    EXTENDS_TRUNCATED_KEY sentinel and fails closed (MR !1647 review
    HP-2/HN-3).
    """
    effective = resolve_extends(job, merged)
    if not effective:
        return False
    if effective.get(EXTENDS_TRUNCATED_KEY):
        return False
    if effective.get("allow_failure"):
        return False
    if effective.get("when") not in AUTOMATIC_WHEN:
        return False
    if "only" in effective or "except" in effective:
        return False
    if effective.get("needs"):
        return False
    rules = effective.get("rules")
    if not isinstance(rules, list) or not rules:
        return False
    first = rules[0]
    if not isinstance(first, dict) or not set(first) <= {"if", "when", "allow_failure"}:
        return False
    if not mr_rule_is_exact(first.get("if")):
        return False
    if first.get("when") not in AUTOMATIC_WHEN:
        return False
    return not first.get("allow_failure")


# MR !1644 review HN-5: the effective script of each worker TS lane must
# equal these lines exactly (compared after extends resolution) — the
# earlier "fragment starts a segment" pins let the lane be hollowed out
# with a prepended `exit 0`, a dropped provisioning line, backgrounded or
# neutralised test commands, or deleted bun test lines. Any deliberate edit
# to a lane's script in .gitlab/ci/validate.yml must update the tuple in
# the same commit, which is the point. Each entry pairs the lane's
# digest-tied image variable with its pinned script lines.
WORKER_TS_LANE_SCRIPTS = {
    "worker-kimi-ts": (
        "$CI_NODE_IMAGE",
        (
            "mkdir -p /etc/ssl/certs",
            "node -e 'require(\"fs\").writeFileSync(\"/etc/ssl/certs/ca-certificates.crt\", require(\"tls\").rootCertificates.join(\"\\n\") + \"\\n\")'",
            "rm -f /etc/apt/sources.list.d/debian.sources",
            "printf '%s\\n' \"deb https://snapshot.debian.org/archive/debian/${CI_DEBIAN_SNAPSHOT}/ bookworm main\" \"deb https://snapshot.debian.org/archive/debian/${CI_DEBIAN_SNAPSHOT}/ bookworm-updates main\" \"deb https://snapshot.debian.org/archive/debian-security/${CI_DEBIAN_SNAPSHOT}/ bookworm-security main\" > /etc/apt/sources.list",
            "sh .gitlab/scripts/ci-apt-with-retry.sh ca-certificates python3",
            "node --test .gitlab/tests/kimi-source-ref.test.mjs",
            "cd kimicode4lunarwing/scripts",
            "npm ci --ignore-scripts",
            "npx tsc -p tsconfig.json",
            "npm test",
        ),
    ),
    "worker-lunardepth-ts": (
        "$CI_NODE_IMAGE",
        (
            "mkdir -p /etc/ssl/certs",
            "node -e 'require(\"fs\").writeFileSync(\"/etc/ssl/certs/ca-certificates.crt\", require(\"tls\").rootCertificates.join(\"\\n\") + \"\\n\")'",
            "rm -f /etc/apt/sources.list.d/debian.sources",
            "printf '%s\\n' \"deb https://snapshot.debian.org/archive/debian/${CI_DEBIAN_SNAPSHOT}/ bookworm main\" \"deb https://snapshot.debian.org/archive/debian/${CI_DEBIAN_SNAPSHOT}/ bookworm-updates main\" \"deb https://snapshot.debian.org/archive/debian-security/${CI_DEBIAN_SNAPSHOT}/ bookworm-security main\" > /etc/apt/sources.list",
            "sh .gitlab/scripts/ci-apt-with-retry.sh ca-certificates python3",
            "cd lunardepth4lunarwing/scripts",
            "npm ci --ignore-scripts",
            "npx tsc -p tsconfig.json",
            "npm test",
            "cd ..",
            "python3 -m unittest discover -s scripts -p '*_test.py'",
            "python3 health_server_test.py",
        ),
    ),
    "worker-opencode-ts": (
        "$CI_BUN_IMAGE",
        (
            "cd opencode4lunarwing",
            "bun install --frozen-lockfile",
            "bun scripts/path_expand_test.ts",
            "bun scripts/task_identity_test.ts",
            "bun scripts/opencode_result_test.ts",
            "bun scripts/task_prompt_test.ts",
            "bun scripts/lunarwing_bridge_test.ts",
            "bun scripts/lunarwing_tool_proxy_test.ts",
            "bun scripts/lunarwing_tool_plugin_test.ts",
            "bun test scripts/task_runner_test.ts",
            "bun scripts/opencode_task_executor_test.ts",
            "bun ../.gitlab/tests/worker_tool_proxy_frame_sync_test.ts",
            "./node_modules/.bin/tsc --noEmit -p scripts/tsconfig.json",
        ),
    ),
    # WI#375 DR-3: the opencode2 bridge's dependency-free TS suites (the
    # executor and bridge suites need the image's built @opencode/client and
    # stay image-gated). Same shape as worker-opencode-ts: digest-tied bun
    # image, lint runner tags, no extends.
    "worker-opencode2-ts": (
        "$CI_BUN_IMAGE",
        (
            "cd opencode2.4lunarwing",
            "bun scripts/path_expand_test.ts",
            "bun scripts/task_prompt_test.ts",
            "bun scripts/opencode_result_test.ts",
            "bun scripts/sdk_surface_test.ts",
            "bun scripts/sdk_surface_assert_test.ts",
            "bun scripts/lunarwing_tool_proxy_test.ts",
            "bun scripts/lunarwing_tool_plugin_test.ts",
            "bun ../.gitlab/tests/worker_tool_proxy_frame_sync_test.ts",
        ),
    ),
    # TUI design 11.3.6 (M1a, F10): the multimodal TUI client lane. Same shape
    # as worker-opencode-ts: digest-tied bun image, lint runner tags, no
    # extends; the four commands run in tui/.
    "tui-ts": (
        "$CI_BUN_IMAGE",
        (
            "cd tui",
            "bun install --frozen-lockfile",
            "./node_modules/.bin/tsc --noEmit",
            "bun test",
        ),
    ),
}

# MR !1647 review HP-1: environment variables (including parallel matrices)
# and pre-clone hooks can bypass an unchanged pinned script. Additional job
# keywords require an explicit allowlist update alongside the lane change.
WORKER_TS_LANE_KEYS = frozenset({
    "stage", "needs", "image", "tags", "rules", "script", "allow_failure",
    "when", "before_script",
})
WORKER_TS_LANE_TAGS = ["$CI_LINT_RUNNER_TAG"]

# MR !1658 review IA-5: global variables reach both worker TS lanes, and a
# name denylist cannot enumerate every environment route that hollows a lane
# out (NODE_OPTIONS and npm_config_* for node/npm, BUN_OPTIONS for bun — a
# `--preload` runs before bun's main script — and PATH/GIT_CHECKOUT with one
# more artifact). Every top-level variable must therefore be listed here;
# adding a global variable means editing this set in the same commit.
GLOBAL_VARIABLE_ALLOWLIST = frozenset({
    "CARGO_HOME", "CARGO_INCREMENTAL", "CARGO_NET_GIT_FETCH_WITH_CLI",
    "CARGO_PROFILE_TEST_DEBUG", "CARGO_TERM_COLOR", "CI_BUN_IMAGE",
    "CI_DEBIAN_SNAPSHOT", "CI_GITLEAKS_IMAGE", "CI_LINT_IMAGE",
    "CI_LINT_RUNNER_TAG", "CI_NODE_IMAGE", "CI_PG_TLS_KEX_IMAGE",
    "CI_RUST_IMAGE", "CI_RUST_RUNNER_TAG", "GET_SOURCES_ATTEMPTS",
    "GIT_DEPTH", "GIT_STRATEGY", "GIT_SUBMODULE_STRATEGY", "PIP_CACHE_DIR",
    "PIP_DISABLE_PIP_VERSION_CHECK", "PIP_ROOT_USER_ACTION",
    "PYTHONDONTWRITEBYTECODE", "RUSTC_WRAPPER", "SCCACHE_CACHE_SIZE",
    "SCCACHE_DIR",
})

# MR !1658 review IA-9: the worker TS lanes (and every lint/rust job)
# select their runner through these tag variables. A root-file or
# later-include override reroutes the pinned jobs to a different runner
# while the tags lists and the variables allowlist stay clean, so the
# resolved values are pinned here; a deliberate runner change edits
# defaults.yml and this table in the same commit.
EXPECTED_RUNNER_TAGS = {
    "CI_LINT_RUNNER_TAG": "lint",
    "CI_RUST_RUNNER_TAG": "rust-x86_64",
}


def lane_bypass_variable(name: object) -> bool:
    """True for variables that can neutralise a worker TS lane's pinned
    script purely from the job environment.

    MR !1647 review (run-121 HP-2 reminder): a top-level `variables:`
    entry reaches every job including both lanes. NODE_OPTIONS makes node
    skip every test (`--test-skip-pattern=.`) or exit immediately
    (`--import=data:...`), and npm reads `npm_config_*` case-insensitively
    (`npm_config_script_shell=/bin/true` turns `npm test` into a no-op). bun
    honours BUN_OPTIONS too (a `--preload` runs before the main script;
    verified in the pinned image, MR !1658 review IA-5), and PATH or
    GIT_CHECKOUT can hollow a lane out with one more artifact, so a name
    denylist is not the defense: every global variable must be in
    GLOBAL_VARIABLE_ALLOWLIST, and this predicate only sharpens the message.
    """
    if not isinstance(name, str):
        return False
    return name == "NODE_OPTIONS" or name.lower().startswith("npm_config_")


def validate_lane_environment_routes(merged: dict, errors: list[str]) -> None:
    """Refuse every merged top-level route into a worker TS lane's
    environment (MR !1647 review HP-2, MR !1658 review IA-1/IA-3/IA-5):
    `default.before_script`/`default.hooks` and the deprecated top-level
    `before_script` are inherited by both lanes; any global variable
    outside GLOBAL_VARIABLE_ALLOWLIST reaches every job; and
    `workflow:rules` variables become pipeline-wide variables (overriding
    same-named globals) on the pipelines the rule matches, so a NODE_OPTIONS
    or an unpinned CI_NODE_IMAGE there bypasses both the script pin and the
    digest pins while the global `variables:` block stays clean. The runner
    tag variables must also resolve to their pinned values (MR !1658 review
    IA-9): an override reroutes the lanes to another runner with the tags
    lists themselves untouched."""
    default_block = merged.get("default")
    if isinstance(default_block, dict):
        for key in ("before_script", "hooks"):
            if default_block.get(key):
                errors.append(
                    f"default.{key} is inherited by the worker TS lanes and can "
                    "bypass the pinned script; remove it from the default block"
                )
    if merged.get("before_script"):  # deprecated global keyword, still honoured
        errors.append(
            "top-level before_script is inherited by the worker TS lanes and can "
            "bypass the pinned script; remove it"
        )
    top_variables = merged.get("variables")
    if isinstance(top_variables, dict):
        bypass = sorted(
            key for key in top_variables
            if lane_bypass_variable(key) or key not in GLOBAL_VARIABLE_ALLOWLIST
        )
        if bypass:
            errors.append(
                f"top-level variables must not set {bypass}; global variables "
                "reach the pinned worker lanes (GLOBAL_VARIABLE_ALLOWLIST)"
            )
    for name, expected in EXPECTED_RUNNER_TAGS.items():
        value = top_variables.get(name) if isinstance(top_variables, dict) else None
        if isinstance(value, dict):  # GitLab's hash form (value:/description:)
            value = value.get("value")
        if value != expected:
            errors.append(
                f"top-level {name} must be {expected!r} (got {value!r}); the "
                "runner tag variables route the worker TS lanes and every "
                "pinned job to their runner, so an override must update "
                "EXPECTED_RUNNER_TAGS in the same commit (MR !1658 review IA-9)"
            )
    workflow = merged.get("workflow")
    workflow_rules = workflow.get("rules") if isinstance(workflow, dict) else None
    if isinstance(workflow_rules, list) and any(
        isinstance(rule, dict) and "variables" in rule for rule in workflow_rules
    ):
        errors.append(
            "workflow:rules must not set variables; they become pipeline-wide "
            "variables that reach the pinned worker lanes"
        )


def validate_worker_ts_lanes(merged: dict, errors: list[str]) -> None:
    """Both worker TS lanes must exist and keep their MR-pipeline wiring.

    MR !1601 review GH-2: neither TS lane was pinned by the validator, so
    deleting the whole block or replacing its rules with `when: never`
    passed every gate silently — exactly the regression class GB-2 was
    about. Require each lane to exist, to run on merge_request_event (per
    the HE-1 exact-predicate first-rule gate on the extends-resolved job),
    to use its digest-tied image variable, and to run exactly its pinned
    script (MR !1644 review HN-5: the extends-resolved script must equal
    WORKER_TS_LANE_SCRIPTS line for line, so a prepended `exit 0`, a
    dropped provisioning line, or a deleted test command fails here). A
    `before_script`, an image entrypoint override, or a non-empty `needs`
    could hollow out the lane just as well, so those stay pinned too
    (HE-2). The kimi lane's pinned commands include the python3
    provisioning (GH-1) from the pinned Debian snapshot (GV-4) with its apt
    retry options (HE-4). Only allowlisted job keys may survive extends
    resolution, and tags must select the lint runner (HP-1); job-level
    variables, parallel matrices and hooks cannot bypass the script pin.
    The same bypasses are refused when they arrive through the merged
    top-level blocks instead of the job: a `default.before_script` /
    `default.hooks` entry (or the deprecated top-level `before_script`) is
    inherited by both lanes, any global variable outside
    GLOBAL_VARIABLE_ALLOWLIST reaches every job, and `workflow:rules` or
    lane `rules` variables reach the pinned script on the pipelines they
    match (MR !1647 review HP-2, MR !1658 review IA-1..IA-6). An extends
    chain beyond the depth budget fails closed via EXTENDS_TRUNCATED_KEY.
    """
    validate_lane_environment_routes(merged, errors)
    for job_name, (image_variable, expected_script) in WORKER_TS_LANE_SCRIPTS.items():
        job = merged.get(job_name)
        if not isinstance(job, dict):
            errors.append(f"{job_name} job missing")
            continue
        effective = resolve_extends(job, merged)
        if effective.get(EXTENDS_TRUNCATED_KEY):
            errors.append(
                f"{job_name} extends chain exceeds the validation depth "
                f"budget ({EXTENDS_DEPTH_BUDGET}); refusing to certify a "
                "partially resolved job"
            )
        unexpected = sorted(set(effective) - WORKER_TS_LANE_KEYS - {EXTENDS_TRUNCATED_KEY})
        if unexpected:
            errors.append(
                f"{job_name} must not set job keys {unexpected}; job-level "
                "variables, parallel matrices or hooks can bypass the pinned script"
            )
        if effective.get("tags") != WORKER_TS_LANE_TAGS:
            errors.append(f"{job_name} tags must be exactly {WORKER_TS_LANE_TAGS}")
        image = effective.get("image")
        if image_name(image) != image_variable:
            errors.append(f"{job_name} must use the {image_variable} image")
        entrypoint = image.get("entrypoint") if isinstance(image, dict) else None
        if entrypoint is not None and entrypoint != [""]:
            errors.append(f"{job_name} must not override its image entrypoint")
        if effective.get("before_script"):
            errors.append(f"{job_name} must not set a before_script")
        # MR !1691 run-137 review IX-2: lane_runs_on_merge_requests refuses a
        # non-empty needs but accepts a missing one, and GitLab hands a
        # lane without needs (or dependencies) every earlier-stage job's
        # artifacts and dotenv variables — which outrank the YAML variables
        # GLOBAL_VARIABLE_ALLOWLIST guards (NODE_OPTIONS/BUN_OPTIONS turn the
        # pinned test commands into no-ops).
        if effective.get("needs") != []:
            errors.append(
                f"{job_name} must declare needs: [] so no artifacts or dotenv "
                "variables from other jobs reach the pinned script"
            )
        rules = effective.get("rules")
        if isinstance(rules, list) and any(
            isinstance(rule, dict) and "variables" in rule for rule in rules
        ):
            errors.append(
                f"{job_name} rules must not set variables; rules:variables "
                "reach the pinned script on the pipelines that rule matches"
            )
        if not lane_runs_on_merge_requests(job, merged):
            errors.append(f"{job_name} must run on merge_request_event")
        script = effective.get("script")
        if not isinstance(script, list) or [str(line) for line in script] != list(expected_script):
            errors.append(
                f"{job_name} script must be exactly the pinned commands "
                f"{list(expected_script)!r} (got {script!r})"
            )


# WI#375 DR-3: the pebble worker's Rust suite runs in the worker-pebble-rust
# MR lane, no longer gated only at the protected image build. The lane
# extends .rust-job for the toolchain bootstrap and pull-only cache instead
# of carrying a digest-tied image variable, so it gets its own pin in the
# shape of validate_worker_ts_lanes: the extends-resolved job must still run
# on merge_request_event (the HE-1 exact-predicate first-rule gate), resolve
# to the $CI_RUST_IMAGE image and rust runner tag, and run exactly the
# pinned script; the job's own keys are limited to the wiring keys so a
# job-level before_script/after_script (replacing the audited bootstrap),
# image/tags override, variables, hooks, or a parallel matrix is refused.
# The same holds at the template level (MR !1669 review IK-8): the resolved
# job may carry only the audited .rust-job keys, and its inherited
# before_script must equal the pinned bootstrap line for line.
PEBBLE_RUST_LANE_JOB_KEYS = frozenset({
    "stage", "needs", "extends", "rules", "script", "allow_failure", "when",
})
# Keys allowed to survive extends resolution (the .rust-job template keys
# plus the job's own wiring keys), and the exact inherited bootstrap: a
# template-level variables/hooks/inherit/parallel entry or a before_script
# `exit 0` would hollow the lane out just like a job-level override (MR
# !1669 review IK-8). A deliberate change to .rust-job's bootstrap must
# update PEBBLE_RUST_LANE_BEFORE_SCRIPT in the same commit.
PEBBLE_RUST_LANE_EFFECTIVE_KEYS = PEBBLE_RUST_LANE_JOB_KEYS | frozenset({
    "image", "tags", "before_script", "after_script", "cache",
})
PEBBLE_RUST_LANE_BEFORE_SCRIPT = (
    'df -h "$CI_PROJECT_DIR"',
    "bash .gitlab/scripts/bootstrap-rust.sh",
    'bash .gitlab/scripts/bootstrap-sccache.sh || { rc=$?; [ "$rc" -eq 75 ] || exit "$rc"; source .gitlab/scripts/disable-sccache.sh; }',
)
PEBBLE_RUST_LANE_SCRIPT = (
    "bash .gitlab/scripts/cargo-ci.sh test -j2 --locked "
    "--manifest-path ../pebble4lunarwing/Cargo.toml",
)

# WI#864: the XMPP bridge and its contract crate are excluded from the ic
# workspace (each has its own Cargo.lock), so the workspace Rust jobs never
# compiled, tested or linted them and a broken bridge change could merge with
# a green pipeline (WI#854's !2707 changed 335 lines of bridge Rust and its
# pipeline was green without compiling any of it). Both crates run here in
# their own invocations from ic/ so the vendored source replacement
# (ic/.cargo/config.toml) applies, with --locked and clippy -D warnings.
# A deliberate command change must update this tuple in the same commit.
XMPP_BRIDGE_RUST_LANE_SCRIPT = (
    "bash .gitlab/scripts/cargo-ci.sh test -j2 --locked "
    "--manifest-path bridges/xmpp-bridge/Cargo.toml",
    "bash .gitlab/scripts/cargo-ci.sh clippy -j2 --locked "
    "--manifest-path bridges/xmpp-bridge/Cargo.toml --all-targets -- -D warnings",
    "bash .gitlab/scripts/cargo-ci.sh test -j2 --locked "
    "--manifest-path openclaw-ports/xmpp/bridge/Cargo.toml",
    "bash .gitlab/scripts/cargo-ci.sh clippy -j2 --locked "
    "--manifest-path openclaw-ports/xmpp/bridge/Cargo.toml --all-targets -- -D warnings",
)
# The lane's full rules list: merge-request pipelines, branch pushes, and
# protected release tags, like the other Rust gates. Pinned exactly so a
# `when: never` replacement or a narrowed rule cannot drop the lane silently.
# The tag rule is built from RELEASE_TAG_PREDICATE, so a release-tag format
# change updates this lane with the canonical predicate.
XMPP_BRIDGE_RUST_LANE_RULES = (
    {"if": '$CI_PIPELINE_SOURCE == "merge_request_event"'},
    {"if": '$CI_PIPELINE_SOURCE == "push" && $CI_COMMIT_BRANCH'},
    {
        "if": '$CI_PIPELINE_SOURCE == "push" && $CI_COMMIT_TAG =~ '
        f'/{RELEASE_TAG_PREDICATE}/ && $CI_COMMIT_REF_PROTECTED == "true"'
    },
    {"when": "never"},
)


def validate_pinned_rust_lane(
    job_name: str, expected_script: tuple, merged: dict, errors: list[str]
) -> None:
    """Pin one `.rust-job`-based lane: existence, extends, keys, bootstrap,
    image, needs, tags, MR rule and the exact script.

    Shared by `worker-pebble-rust` (WI#375 DR-3) and `rust-xmpp-bridge`
    (WI#864) so the two lanes cannot drift apart: a lane that stops
    extending `.rust-job`, inherits a template-level `variables`/`hooks`/
    `parallel`/`inherit` entry, loses `needs: []`, or runs a different
    script than the pinned tuple fails here.
    """
    job = merged.get(job_name)
    if not isinstance(job, dict):
        errors.append(f"{job_name} job missing")
        return
    if job.get("extends") != ".rust-job":
        errors.append(
            f"{job_name} must extend .rust-job (the pinned rust "
            "toolchain bootstrap and pull-only cache template)"
        )
    unexpected = sorted(set(job) - PEBBLE_RUST_LANE_JOB_KEYS)
    if unexpected:
        errors.append(
            f"{job_name} must not set job keys {unexpected}; "
            "job-level variables, parallel matrices, hooks or a "
            "before_script/after_script can bypass the pinned script"
        )
    effective = resolve_extends(job, merged)
    if effective.get(EXTENDS_TRUNCATED_KEY):
        errors.append(
            f"{job_name} extends chain exceeds the validation depth "
            f"budget ({EXTENDS_DEPTH_BUDGET}); refusing to certify a "
            "partially resolved job"
        )
    inherited = sorted(
        set(effective) - PEBBLE_RUST_LANE_EFFECTIVE_KEYS - {EXTENDS_TRUNCATED_KEY}
    )
    if inherited:
        errors.append(
            f"{job_name} must not inherit job keys {inherited}; "
            "template-level variables, hooks, inherit or parallel can bypass "
            "the pinned script"
        )
    before_script = effective.get("before_script")
    if not isinstance(before_script, list) or [
        str(line) for line in before_script
    ] != list(PEBBLE_RUST_LANE_BEFORE_SCRIPT):
        errors.append(
            f"{job_name} before_script must be exactly the pinned "
            f".rust-job bootstrap {list(PEBBLE_RUST_LANE_BEFORE_SCRIPT)!r}"
        )
    # MR !1691 run-137 review IX-1: the .rust-job image is a bare name. An
    # inherited entrypoint (or any other image key) can skip the job script
    # just like the TS lanes' entrypoint override (MR !1627 review HE-2),
    # so pin the whole value, not just image_name().
    if effective.get("image") not in ("$CI_RUST_IMAGE", {"name": "$CI_RUST_IMAGE"}):
        errors.append(
            f"{job_name} must resolve to exactly the $CI_RUST_IMAGE "
            "image (no entrypoint or other image keys)"
        )
    # MR !1691 run-137 review IX-2: a lane without needs: [] in a later stage
    # receives every earlier-stage job's artifacts and dotenv variables
    # (CARGO_TARGET_<triple>_RUNNER=true turns cargo test into a no-op that
    # exits 0).
    if effective.get("needs") != []:
        errors.append(
            f"{job_name} must declare needs: [] so no artifacts or "
            "dotenv variables from other jobs reach the pinned script"
        )
    if effective.get("tags") != ["$CI_RUST_RUNNER_TAG"]:
        errors.append(f"{job_name} tags must be exactly ['$CI_RUST_RUNNER_TAG']")
    rules = effective.get("rules")
    if isinstance(rules, list) and any(
        isinstance(rule, dict) and "variables" in rule for rule in rules
    ):
        errors.append(
            f"{job_name} rules must not set variables; "
            "rules:variables reach the pinned script on the pipelines that "
            "rule matches"
        )
    if not lane_runs_on_merge_requests(job, merged):
        errors.append(f"{job_name} must run on merge_request_event")
    script = effective.get("script")
    if not isinstance(script, list) or [str(line) for line in script] != list(expected_script):
        errors.append(
            f"{job_name} script must be exactly the pinned commands "
            f"{list(expected_script)!r} (got {script!r})"
        )


def validate_pebble_rust_lane(merged: dict, errors: list[str]) -> None:
    validate_pinned_rust_lane(
        "worker-pebble-rust", PEBBLE_RUST_LANE_SCRIPT, merged, errors
    )


def validate_xmpp_bridge_rust_lane(merged: dict, errors: list[str]) -> None:
    """WI#864: the XMPP bridge and its contract crate get their own Rust
    lane, so a change to either cannot merge with a green pipeline unless
    both build with --locked, pass their tests, and pass clippy -D warnings.

    Beyond the shared pinned-lane checks, the full rules list is pinned:
    the lane must run on merge-request pipelines, branch pushes, and
    protected release tags (the same coverage as the other Rust gates), and
    a `when: never` replacement or a narrowed rule fails here.
    """
    validate_pinned_rust_lane(
        "rust-xmpp-bridge", XMPP_BRIDGE_RUST_LANE_SCRIPT, merged, errors
    )
    job = merged.get("rust-xmpp-bridge")
    if not isinstance(job, dict):
        return
    effective = resolve_extends(job, merged)
    rules = effective.get("rules")
    if not isinstance(rules, list) or rules != list(XMPP_BRIDGE_RUST_LANE_RULES):
        errors.append(
            "rust-xmpp-bridge rules must be exactly the pinned MR/branch/tag "
            f"gate {list(XMPP_BRIDGE_RUST_LANE_RULES)!r} (got {rules!r})"
        )


def validate_cavepony_version(merged: dict, errors: list[str]) -> None:
    """Catch release metadata drift before the expensive WASM/host test job."""
    expected = merged.get("cavepony-wasm", {}).get("variables", {}).get("CAVEPONY_EXPECTED_VERSION")
    if not isinstance(expected, str) or not re.fullmatch(r"\d+\.\d+\.\d+", expected):
        errors.append("cavepony-wasm must declare CAVEPONY_EXPECTED_VERSION")
        return

    source = "ic/tools-src/cavepony"
    versions = {}
    for relative in (
        "ic/registry/tools/cavepony-tool.json", f"{source}/cavepony-tool.capabilities.json",
        f"{source}/Cargo.toml", f"{source}/Cargo.lock",
    ):
        try:
            text = (ROOT / relative).read_text(encoding="utf-8")
            if relative.endswith(".json"):
                versions[relative] = [json.loads(text).get("version")]
            elif relative.endswith("Cargo.toml"):
                versions[relative] = [tomllib.loads(text).get("package", {}).get("version")]
            else:
                versions[relative] = [
                    package.get("version") for package in tomllib.loads(text).get("package", [])
                    if package.get("name") == "cavepony-tool" and "source" not in package
                ]
        except (OSError, ValueError) as error:
            errors.append(f"cannot read Cavepony release metadata {relative}: {error}")
    for relative, actual in versions.items():
        if actual != [expected]:
            errors.append(f"{relative} Cavepony version {actual!r} != CI expectation {expected!r}")


def expiry_horizon(today: datetime.date, months: int) -> datetime.date:
    """Calendar `months` after `today`, clamped to the target month's last
    day — the furthest expiry a trivy-ignore entry may carry (WI#361)."""
    month_index = today.year * 12 + today.month - 1 + months
    year, month = divmod(month_index, 12)
    day = min(today.day, calendar.monthrange(year, month + 1)[1])
    return datetime.date(year, month + 1, day)


def validate_trivy_ignore(errors: list[str], today: datetime.date | None = None) -> None:
    """WI#361: every non-comment line of .gitlab/trivy-ignore must be
    `CVE-<id> exp:YYYY-MM-DD`. Trivy's plain ignore-file parser
    (pkg/result/ignore.go getExpirationDate) only recognises the `exp:`
    prefix, so the former `expiring:` spelling silently made every
    suppression permanent — `expired` entries are what make the worker-scan
    gate fail again for re-review. Also reject a syntactically valid but
    non-calendar date, and any expiry more than six months out, so a
    far-future date cannot stand in for re-verification against the current
    Debian snapshot. Fails closed when the file is missing: the worker-scan
    job passes it to `trivy image --ignorefile --exit-code 1`."""
    if not TRIVY_IGNORE.is_file():
        errors.append(".gitlab/trivy-ignore missing; the worker-scan gate references it")
        return
    today = today or datetime.date.today()
    horizon = expiry_horizon(today, TRIVY_IGNORE_MAX_EXPIRY_MONTHS)
    for lineno, line in enumerate(
        TRIVY_IGNORE.read_text(encoding="utf-8").splitlines(), start=1
    ):
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        if not TRIVY_IGNORE_ENTRY.fullmatch(stripped):
            errors.append(
                f".gitlab/trivy-ignore:{lineno} must match "
                f"'CVE-<id> exp:YYYY-MM-DD' (Trivy only parses the exp: prefix): "
                f"{stripped!r}"
            )
            continue
        expiry_text = stripped.rsplit("exp:", 1)[1]
        try:
            expiry = datetime.date.fromisoformat(expiry_text)
        except ValueError:
            errors.append(
                f".gitlab/trivy-ignore:{lineno} expiry {expiry_text!r} "
                "is not a real calendar date"
            )
            continue
        if expiry > horizon:
            errors.append(
                f".gitlab/trivy-ignore:{lineno} expiry {expiry} is more than "
                f"{TRIVY_IGNORE_MAX_EXPIRY_MONTHS} months out (beyond {horizon}); "
                "re-verify the finding against the current Debian snapshot instead"
            )


def validate_trivy_gate_inputs(merged: dict, errors: list[str]) -> None:
    """WI#361 (run-143 JP-1): the ignore-file guard only holds if the gate
    reads nothing else. trivy also loads trivy.yaml from its working
    directory (the checkout) and TRIVY_* environment variables; either can
    set ignore-unfixed (or vex, skip-dirs, ...) and hide every unfixed
    CRITICAL with no expiry. Pin the gate command and allowlist TRIVY_*
    variables in every place GitLab can set them for a scan job."""
    validate_worker_scan_pins(merged, errors)
    sources = [("top-level variables", merged.get("variables"))]
    workflow = merged.get("workflow")
    if isinstance(workflow, dict):
        for rule in workflow.get("rules", []) or []:
            if isinstance(rule, dict):
                sources.append(("workflow rule variables", rule.get("variables")))
    for name, job in merged.items():
        if not isinstance(job, dict) or not (name == ".worker-scan" or extends_template(job, ".worker-scan")):
            continue
        sources.append((name + " variables", job.get("variables")))
        for rule in job.get("rules", []) or []:
            if isinstance(rule, dict):
                sources.append((name + " rule variables", rule.get("variables")))
    for label, variables in sources:
        if not isinstance(variables, dict):
            continue
        for key in variables:
            if str(key).upper().startswith("TRIVY_") and key not in TRIVY_SCAN_VARIABLES:
                errors.append(
                    f"{label} set {key}; only {sorted(TRIVY_SCAN_VARIABLES)} "
                    "may reach the worker-scan trivy run"
                )


def validate_worker_scan_shape(name: str, effective: dict, errors: list[str]) -> None:
    unexpected = sorted(set(effective) - WORKER_SCAN_EFFECTIVE_KEYS)
    if unexpected:
        errors.append(
            f"{name} must not carry job keys {unexpected}; hooks, before_script, "
            "after_script, allow_failure, when or inherit can hollow out the gate"
        )
    if effective.get("script") != WORKER_SCAN_SCRIPT:
        errors.append(
            f"{name} must run the CRITICAL gate inside exactly WORKER_SCAN_SCRIPT "
            f"(gate line {TRIVY_GATE_COMMAND.strip()!r} ...)"
        )
    for key, expected in WORKER_SCAN_PINNED_VALUES.items():
        if effective.get(key) != expected:
            errors.append(f"{name} {key} must be exactly {expected!r}")
    rules = effective.get("rules")
    rules = rules if isinstance(rules, list) else []
    if any(isinstance(rule, dict) and "variables" in rule for rule in rules):
        errors.append(f"{name} rules must not set variables; they reach the trivy gate")
    tag_rules = [
        rule for rule in rules
        if isinstance(rule, dict) and "CI_COMMIT_TAG" in str(rule.get("if", ""))
    ]
    if len(tag_rules) != 1 or set(tag_rules[0]) != {"if"}:
        errors.append(
            f"{name} needs exactly one release-tag rule carrying only `if`; a rule "
            "allow_failure or when there makes the release gate advisory"
        )


def validate_worker_scan_pins(merged: dict, errors: list[str]) -> None:
    """MR !1750 review (run 162): pin the scan template and every
    worker-*-scan job by their extends-resolved view, the way
    validate_advisory_gates_not_optional pins the advisory gates."""
    template = merged.get(".worker-scan")
    if not isinstance(template, dict):
        errors.append(".worker-scan template missing")
        return
    own = sorted(set(template) - WORKER_SCAN_EFFECTIVE_KEYS)
    if own:
        errors.append(f".worker-scan must not set {own}")
    validate_worker_scan_shape(".worker-scan", resolve_extends(template, merged), errors)
    for worker in WORKER_NAMES:
        name = f"worker-{worker}-scan"
        job = merged.get(name)
        if not isinstance(job, dict):
            continue  # validate_worker_publication reports the missing job
        own = sorted(set(job) - WORKER_SCAN_JOB_KEYS)
        if own:
            errors.append(
                f"{name} must not set job keys {own}; only extends and needs may "
                "differ from .worker-scan"
            )
        if job.get("extends") not in (".worker-scan", [".worker-scan"]):
            errors.append(f"{name} must extend exactly .worker-scan and nothing else")
        validate_worker_scan_shape(name, resolve_extends(job, merged), errors)


def cache_policies(job: object) -> list[str]:
    if not isinstance(job, dict):
        return []
    cache = job.get("cache", [])
    entries = cache if isinstance(cache, list) else [cache]
    return [str(entry.get("policy", "pull-push")) for entry in entries if isinstance(entry, dict)]


CACHE_REFRESH_CONDITION = (
    '$CI_PIPELINE_SOURCE == "push" && $CI_COMMIT_BRANCH == $CI_DEFAULT_BRANCH '
    '&& $CI_COMMIT_REF_PROTECTED == "true"'
)


def validate_cache_trust(merged: dict, errors: list[str]) -> None:
    """IU-3: validation jobs only read caches; one protected push job writes.

    Check the merged, extends-resolved jobs, including push-only, implicit
    pull-push and variable policies. A substring in the writer's rule is not
    sufficient: an OR branch could also enable it in an MR pipeline.
    """
    for template_name in (".python-job", ".rust-job", ".rust-msrv-job"):
        policies = cache_policies(resolve_extends(merged.get(template_name), merged))
        if not policies or any(policy != "pull" for policy in policies):
            errors.append(f"{template_name} validation caches must be fixed pull-only")

    if merged.get("cache"):
        errors.append("top-level cache is not allowed; declare caches on job templates")
    for name, job in merged.items():
        if not isinstance(job, dict):
            continue
        effective = resolve_extends(job, merged)
        if effective.get(EXTENDS_TRUNCATED_KEY):
            errors.append(f"{name} cache trust cannot validate a truncated extends chain")
        if name != "rust-cache-refresh" and any(
            policy != "pull" for policy in cache_policies(effective)
        ):
            errors.append(f"{name} validation caches must be fixed pull-only")
        cache = effective.get("cache", [])
        entries = cache if isinstance(cache, list) else [cache]
        if any(
            isinstance(entry, dict) and entry.get("unprotect", False) is not False
            for entry in entries
        ):
            errors.append(f"{name} must not use cache:unprotect; keep protected caches separate")

    refresh = resolve_extends(merged.get("rust-cache-refresh"), merged)
    policies = cache_policies(refresh)
    if not policies or any(policy != "pull-push" for policy in policies):
        errors.append("rust-cache-refresh must declare fixed pull-push caches")
    if refresh.get("rules") != [{"if": CACHE_REFRESH_CONDITION}, {"when": "never"}]:
        errors.append("rust-cache-refresh rules must be exactly the protected default-branch push gate")
    if refresh.get("variables"):
        errors.append("rust-cache-refresh must not override variables used by its protected push gate")
    # Exactly one default-feature check per context, while retaining the
    # literal pull-only cache policy on untrusted validation jobs.
    check = resolve_extends(merged.get("rust-check-default"), merged)
    if check.get("rules") != [
        {"if": CACHE_REFRESH_CONDITION, "when": "never"}, {"when": "on_success"}
    ]:
        errors.append("rust-check-default must complement the protected cache writer")
    if check.get("script") != refresh.get("script"):
        errors.append("the cache writer must perform the same default-feature check")
    if refresh.get("needs") != ["cargo-metadata"]:
        errors.append("rust-cache-refresh must check directly after cargo-metadata")
    for name in ("rust-test-lib", "cavepony-wasm"):
        needs = resolve_extends(merged.get(name), merged).get("needs", [])
        for producer in ("rust-check-default", "rust-cache-refresh"):
            if {"job": producer, "artifacts": False, "optional": True} not in needs:
                errors.append(f"{name} must wait for whichever default check is present")


def extract_arg_default(text: str, arg: str) -> str | None:
    match = re.search(rf"^ARG {arg}=(\S+)", text, re.MULTILINE)
    return match.group(1) if match else None


def dockerfile_stages(text: str) -> list[tuple[str, list[str]]]:
    """Split a Dockerfile into (stage name, instructions) pairs.

    Instructions before the first FROM form the global scope, whose ARGs are
    only visible to a stage that re-declares them. The stage name is the
    `AS` alias, or the image for an unnamed stage."""
    stages: list[tuple[str, list[str]]] = []
    name = ""
    current: list[str] = []
    for instruction in dockerfile_instructions(text):
        if instruction.startswith("FROM "):
            if current:
                stages.append((name, current))
            words = instruction.split()
            name = words[-1] if len(words) >= 4 and words[-2].upper() == "AS" else words[1]
            current = []
            continue
        current.append(instruction)
    stages.append((name, current))
    return stages


def stage_arg_defaults(instructions: list[str], arg: str) -> list[str]:
    """Every `ARG <arg>[=default]` declaration inside one stage's
    instructions, in file order."""
    defaults: list[str] = []
    for instruction in instructions:
        match = re.fullmatch(rf"ARG {arg}(?:=(\S*))?", instruction)
        if match:
            defaults.append(match.group(1) or "")
    return defaults


def stage_references_arg(instructions: list[str], arg: str) -> bool:
    """Whether a stage puts the build argument in scope for a RUN.

    A re-declared ARG is a real build input when a RUN can read it, and that
    includes the implicit environment a committed gate script inherits: a gate
    that runs inside a `RUN` with no reference to the ARG in the instruction
    text still reads it, which is how the kimi gate consumes both pins. A
    re-declaration that only declares the ARG leaves it inert.
    """
    pattern = re.compile(rf"\$\{{{arg}\}}|\${arg}\b")
    if any(pattern.search(instruction) for instruction in instructions):
        return True
    return any(
        instruction.startswith("RUN ") and "verify-source-ref.mjs" in instruction
        for instruction in instructions
    )


def kimi_source_ref_stage_errors(kimi_text: str) -> list[str]:
    """WI#1190: the kimi commit pin must be a real build input.

    A global ARG declared before the first FROM is invisible to every stage
    unless that stage re-declares it, so the pin used to reach no RUN, could
    not be overridden by --build-arg and left no trace in the image. Both
    stages must re-declare it, must not override the global default (the
    reviewed pin lives in exactly one place) and must record it."""
    global_defaults = stage_arg_defaults(dockerfile_stages(kimi_text)[0][1], "KIMI_SOURCE_REF")
    reviewed = global_defaults[0] if global_defaults else ""
    if not reviewed:
        return ["kimicode4lunarwing/Dockerfile must declare a global ARG KIMI_SOURCE_REF default"]
    errors: list[str] = []
    for stage, instructions in dockerfile_stages(kimi_text)[1:]:
        defaults = stage_arg_defaults(instructions, "KIMI_SOURCE_REF")
        if not defaults:
            errors.append(
                f"kimicode4lunarwing/Dockerfile {stage} stage must re-declare "
                "ARG KIMI_SOURCE_REF; a global ARG is invisible to a stage"
            )
            continue
        for value in defaults:
            if value and value != reviewed:
                errors.append(
                    f"kimicode4lunarwing/Dockerfile {stage} stage overrides the reviewed "
                    f"KIMI_SOURCE_REF {reviewed!r} with {value!r}"
                )
        declaration = next(i for i, line in enumerate(instructions)
                           if re.fullmatch(r"ARG KIMI_SOURCE_REF(?:=\S*)?", line))
        if stage_references_arg(instructions[:declaration], "KIMI_SOURCE_REF"):
            errors.append(
                f"kimicode4lunarwing/Dockerfile {stage} stage must re-declare "
                "ARG KIMI_SOURCE_REF before its first use"
            )
        if not stage_references_arg(instructions[declaration + 1:], "KIMI_SOURCE_REF"):
            errors.append(
                f"kimicode4lunarwing/Dockerfile {stage} stage declares ARG KIMI_SOURCE_REF "
                "but never reads it, so the pin is still not a build input"
            )
    return errors


def kimi_source_ref_label_errors(kimi_text: str) -> list[str]:
    """The shipped image must record the pin in its config, so the commit is
    recoverable from the image independently of the LunarWing revision."""
    for stage, instructions in dockerfile_stages(kimi_text)[1:]:
        if stage.lower() != "runtime":
            continue
        for instruction in instructions:
            if instruction.startswith("LABEL ") and (
                'org.opencontainers.image.kimi-source-ref="${KIMI_SOURCE_REF}"' in instruction
            ):
                return []
        return [
            "kimicode4lunarwing/Dockerfile runtime stage must label the image "
            'org.opencontainers.image.kimi-source-ref="${KIMI_SOURCE_REF}"'
        ]
    return ["kimicode4lunarwing/Dockerfile has no runtime stage to label with KIMI_SOURCE_REF"]


def pebble_source_ref_stage_errors(pebble_text: str) -> list[str]:
    """WI#1200: the pebble commit pin must be visible to the runtime stage.

    PEBBLE_REF is declared globally and used only by the builder stage's
    shape check, fetch and rev-parse tie; Docker exposes a global ARG only to
    a stage that re-declares it, so the runtime stage saw an empty value and
    the shipped image carried no upstream-commit record. The runtime stage
    must re-declare it without overriding the reviewed default and must read
    it (the label/ENV below are the read), so the provenance record cannot
    rot back out silently."""
    global_defaults = stage_arg_defaults(dockerfile_stages(pebble_text)[0][1], "PEBBLE_REF")
    reviewed = global_defaults[0] if global_defaults else ""
    if not reviewed:
        return ["pebble4lunarwing/Dockerfile must declare a global ARG PEBBLE_REF default"]
    errors: list[str] = []
    for stage, instructions in dockerfile_stages(pebble_text)[1:]:
        if stage.lower() != "runtime":
            continue
        defaults = stage_arg_defaults(instructions, "PEBBLE_REF")
        if not defaults:
            errors.append(
                "pebble4lunarwing/Dockerfile runtime stage must re-declare "
                "ARG PEBBLE_REF; a global ARG is invisible to a stage"
            )
            continue
        for value in defaults:
            if value and value != reviewed:
                errors.append(
                    f"pebble4lunarwing/Dockerfile runtime stage overrides the reviewed "
                    f"PEBBLE_REF {reviewed!r} with {value!r}"
                )
        declaration = next(i for i, line in enumerate(instructions)
                           if re.fullmatch(r"ARG PEBBLE_REF(?:=\S*)?", line))
        if stage_references_arg(instructions[:declaration], "PEBBLE_REF"):
            errors.append(
                "pebble4lunarwing/Dockerfile runtime stage must re-declare "
                "ARG PEBBLE_REF before its first use"
            )
        if not stage_references_arg(instructions[declaration + 1:], "PEBBLE_REF"):
            errors.append(
                "pebble4lunarwing/Dockerfile runtime stage declares ARG PEBBLE_REF "
                "but never reads it, so the pin is still not stamped into the image"
            )
    return errors


def pebble_source_ref_label_errors(pebble_text: str) -> list[str]:
    """WI#1200: the shipped image must record the pin in its config, so the
    upstream commit is recoverable from the image independently of the
    LunarWing revision (mirrors kimi_source_ref_label_errors)."""
    for stage, instructions in dockerfile_stages(pebble_text)[1:]:
        if stage.lower() != "runtime":
            continue
        values = []
        for instruction in instructions:
            if not instruction.startswith("LABEL "):
                continue
            try:
                fields = shlex.split(instruction[6:])
            except ValueError:
                return ["pebble4lunarwing/Dockerfile has a malformed runtime LABEL"]
            for field in fields:
                key, _, value = field.partition("=")
                if key == "org.lunarwing.pebble.revision":
                    values.append(value)
        if values == ["${PEBBLE_REF}"]:
            return []
        return [
            "pebble4lunarwing/Dockerfile runtime stage must label the image "
            'org.lunarwing.pebble.revision="${PEBBLE_REF}" exactly once'
        ]
    return ["pebble4lunarwing/Dockerfile has no runtime stage to label with PEBBLE_REF"]


def kimi_source_ref_gate_errors(kimi_text: str) -> list[str]:
    """Both installs must run the committed gate, so an override of either
    build-arg cannot publish an image whose provenance record names a commit
    the installed tarball was not built from."""
    label = "kimicode4lunarwing/Dockerfile"
    gate = "node /opt/kimi-cli/verify-source-ref.mjs /opt/kimi-cli"
    if not KIMI_SOURCE_REF_GATE.is_file():
        return [f"{label} runs {gate} but kimi-cli/verify-source-ref.mjs is missing"]
    errors: list[str] = []
    for stage, instructions in dockerfile_stages(kimi_text)[1:]:
        runs = [instruction for instruction in instructions if instruction.startswith("RUN ")]
        if not any(gate in instruction and "--network=none" in instruction for instruction in runs):
            errors.append(
                f"{label} {stage} stage must run `{gate}` with --network=none so the "
                "commit pin gates the build"
            )
    return errors


def kimi_source_ref_map_errors(kimi_version: str, kimi_source_ref: str) -> list[str]:
    """WI#1190: bind the kimi commit pin to the version it was built from.

    The three checks KIMI_SOURCE_REF already had — Dockerfile default equals
    the build script's build-arg, source_ref equals the Dockerfile default,
    and the value is 40 hex characters — are shape checks. None of them
    compares the commit to the version the lane installs, so a version bump
    that forgot the pin, or a pin naming an unrelated project's commit,
    passed every gate. The committed map is the reviewed record of which
    commit, tarball and integrity each version was published from; the
    installed lockfile entry is checked against it as well as the root
    dependency, so a consistently wrong pin cannot hide behind a matching
    pair."""
    label = "kimicode4lunarwing/kimi-cli/source-ref.json"
    if not KIMI_SOURCE_REF_MAP.is_file():
        return [f"{label} missing; the kimi commit pin cannot be tied to KIMI_CODE_VERSION"]
    try:
        raw = KIMI_SOURCE_REF_MAP.read_bytes()
        data = json.loads(
            raw,
            object_pairs_hook=_reject_duplicate_json_keys,
            parse_constant=_reject_json_constant,
        )
    except (OSError, ValueError) as error:
        return [f"{label} is not strict JSON: {error}"]
    errors: list[str] = []
    if raw != (json.dumps(data, indent=1, ensure_ascii=False) + "\n").encode("utf-8"):
        errors.append(
            f"{label} must be committed pretty-printed (json.dumps indent=1, "
            "ensure_ascii=False, key order kept, one trailing newline) so refreshes stay reviewable"
        )
    if not isinstance(data, dict):
        return [f"{label} must be a JSON object"]
    if data.get("package") != KIMI_PACKAGE:
        errors.append(f"{label} must map {KIMI_PACKAGE!r}, got {data.get('package')!r}")
    releases = data.get("releases")
    if not isinstance(releases, dict) or not releases:
        errors.append(f"{label} must carry a non-empty releases object")
        return errors
    for version, release in releases.items():
        source_ref = release.get("source_ref") if isinstance(release, dict) else None
        if not isinstance(source_ref, str) or not re.fullmatch(r"[0-9a-f]{40}", source_ref):
            errors.append(f"{label} release {version!r} must pin a full 40-hex commit")
    if errors:
        return errors
    if kimi_version not in releases:
        errors.append(
            f"{label} has no reviewed entry for KIMI_CODE_VERSION {kimi_version!r}; a "
            "version bump must add the commit, tarball and integrity it was published from"
        )
        return errors
    release = releases[kimi_version]
    if release["source_ref"] != kimi_source_ref:
        errors.append(
            f"{label} records {kimi_version} at {release['source_ref']!r}, but the "
            f"Dockerfile pins KIMI_SOURCE_REF {kimi_source_ref!r}"
        )
    try:
        lock = json.loads(KIMI_CLI_LOCK.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return errors  # the lockfile itself is already reported by the caller
    installed = lock.get("packages", {}).get(f"node_modules/{KIMI_PACKAGE}")
    if not isinstance(installed, dict):
        errors.append(
            "kimicode4lunarwing/kimi-cli/package-lock.json has no installed "
            f"node_modules/{KIMI_PACKAGE} entry"
        )
        return errors
    errors.extend(kimi_installed_entry_errors(label, kimi_version, release, installed))
    return errors


def kimi_installed_entry_errors(
    label: str, kimi_version: str, release: dict, installed: dict
) -> list[str]:
    """The reviewed record and the lockfile's installed package entry must
    agree on the version, the tarball and the digest, and each must be
    well-formed. npm installs the installed entry, not the root dependency,
    so this is the entry that has to be reviewed."""
    errors: list[str] = []
    lock = "kimicode4lunarwing/kimi-cli/package-lock.json"
    if installed.get("version") != kimi_version:
        errors.append(
            f"{lock} installs {KIMI_PACKAGE} {installed.get('version')!r} != "
            f"Dockerfile KIMI_CODE_VERSION {kimi_version!r}"
        )
    for field, key in (("tarball", "resolved"), ("integrity", "integrity")):
        expected = release.get(field)
        actual = installed.get(key)
        if not isinstance(expected, str) or not expected:
            errors.append(f"{label} release {kimi_version!r} must record the reviewed {field}")
        elif actual != expected:
            errors.append(
                f"{lock} installed entry {key} {actual!r} differs from the reviewed "
                f"{field} {expected!r}"
            )
        elif not KIMI_REVIEWED_FIELD_SHAPES[field].fullmatch(expected):
            errors.append(f"{label} release {kimi_version!r} has a malformed {field} {expected!r}")
    return errors


# WI#467 (run-200 review NK-2): the opencode builder stage from the package
# WORKDIR up to the next FROM, as logical instructions (see
# dockerfile_instructions). Pinned exactly: dropping the MODELS_DEV_API_JSON
# or loopback OPENCODE_MODELS_URL assignment, dropping the snapshot guard, or
# adding a later step that rebuilds with a live models.dev fetch all fail
# here instead of only at the protected clean-rebuild check. An OPENCODE_REF
# bump that changes these steps updates this tuple in the same commit.
OPENCODE_MODELS_DEV_BUILD_STEPS = (
    "WORKDIR /build/opencode/packages/opencode",
    "COPY models-dev/api.json /build/models-dev-api.json",
    "COPY scripts/check_models_dev_snapshot.py /build/check_models_dev_snapshot.py",
    " ".join((
        "RUN set -eu;",
        """actual="$(sha256sum /build/models-dev-api.json | cut -d' ' -f1)";""",
        """[ "$actual" = "${MODELS_DEV_SNAPSHOT_SHA256}" ] || {""",
        """echo "models.dev snapshot sha256 mismatch: got $actual, expected""",
        """${MODELS_DEV_SNAPSHOT_SHA256}" >&2;""",
        "exit 1;",
        "};",
        "python3 /build/check_models_dev_snapshot.py script/generate.ts /build/models-dev-api.json;",
        "MODELS_DEV_API_JSON=/build/models-dev-api.json OPENCODE_MODELS_URL=http://127.0.0.1:9",
        "bun run build -- --single",
    )),
    " ".join((
        "RUN set -e;",
        "set -- dist/opencode-*/bin/opencode;",
        """[ "$#" -eq 1 ] && [ -x "$1" ];""",
        """install -D -m 0755 "$1" /out/bin/opencode;""",
        "install -d /out/sdk;",
        "cp /build/opencode/packages/sdk/js/package.json /out/sdk/package.json;",
        "cp -a /build/opencode/packages/sdk/js/src /out/sdk/src",
    )),
)


def dockerfile_instructions(text: str, *, preserve_args: bool = False) -> list[str]:
    """Logical Dockerfile instructions: comment and blank lines dropped (also
    inside a continuation, as Docker does), backslash continuations joined,
    whitespace runs collapsed to one space and the keyword upper-cased, so a
    pin compares instructions rather than layout. COPY readers instead need
    the actual arguments: continuations don't insert a separator and even
    consecutive spaces can be part of a JSON filename."""
    instructions: list[str] = []
    current: list[str] = []

    def flush() -> None:
        if preserve_args:
            words = "".join(current).split(maxsplit=1)
        else:
            words = " ".join(current).split()
        if words:
            instructions.append(" ".join([words[0].upper(), *words[1:]]))
        current.clear()

    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if preserve_args:
            line = raw.rstrip(" \t")
        if line.endswith("\\"):
            current.append(line[:-1])
            continue
        current.append(line)
        flush()
    if current:
        flush()
    return instructions


def opencode_models_dev_build_errors(opencode_text: str) -> list[str]:
    """WI#467: the builder stage's models.dev build tail must be exactly
    OPENCODE_MODELS_DEV_BUILD_STEPS and must sit in the `AS builder` stage."""
    instructions = dockerfile_instructions(opencode_text)
    workdir = OPENCODE_MODELS_DEV_BUILD_STEPS[0]
    starts = [index for index, instruction in enumerate(instructions) if instruction == workdir]
    if len(starts) != 1:
        return [f"OpenCode Dockerfile must contain exactly one '{workdir}' (WI#467 models.dev build pin)"]
    start = starts[0]
    stage = next(
        (instruction for instruction in reversed(instructions[:start]) if instruction.startswith("FROM ")),
        "",
    )
    if not stage.lower().endswith(" as builder"):
        return [f"OpenCode Dockerfile '{workdir}' must be in the 'AS builder' stage (WI#467 models.dev build pin)"]
    tail: list[str] = []
    for instruction in instructions[start:]:
        if instruction.startswith("FROM "):
            break
        tail.append(instruction)
    if tuple(tail) != OPENCODE_MODELS_DEV_BUILD_STEPS:
        return [
            "OpenCode builder stage from '" + workdir + "' to the next FROM differs from the "
            "reviewed WI#467 models.dev build steps (validate_config.OPENCODE_MODELS_DEV_BUILD_STEPS)"
        ]
    return []


def _reject_duplicate_json_keys(pairs: list[tuple[str, object]]) -> dict[str, object]:
    seen: set[str] = set()
    for key, _ in pairs:
        if key in seen:
            raise ValueError(f"duplicate key {key!r}")
        seen.add(key)
    return dict(pairs)


def _reject_json_constant(name: str) -> object:
    raise ValueError(f"non-standard JSON constant {name}")


def models_dev_snapshot_errors(path: pathlib.Path) -> list[str]:
    """WI#467 (run-200 review NK-3): the snapshot is compiled into the opencode
    binary as code (a Bun define), so it must be strict JSON (one non-empty
    object, no duplicate keys, no NaN/Infinity), committed in the canonical
    pretty layout (json.dumps indent=1, ensure_ascii=False, key order kept,
    one trailing newline) so every refresh diffs line by line."""
    label = "opencode4lunarwing/models-dev/api.json"
    try:
        raw = path.read_bytes()
        data = json.loads(
            raw,
            object_pairs_hook=_reject_duplicate_json_keys,
            parse_constant=_reject_json_constant,
        )
    except (OSError, ValueError) as error:
        return [f"{label} is not strict JSON: {error}"]
    if not isinstance(data, dict) or not data:
        return [f"{label} must be a non-empty JSON object"]
    if raw != (json.dumps(data, indent=1, ensure_ascii=False) + "\n").encode("utf-8"):
        return [
            f"{label} must be committed pretty-printed (json.dumps indent=1, "
            "ensure_ascii=False, key order kept, one trailing newline) so refreshes stay reviewable"
        ]
    return []


def worker_case_blocks(build_script: str) -> dict[str, str]:
    """Extract each worker's case block from build-worker-image.sh so pin
    checks bind to the right lane — opencode and opencode2 share the
    OPENCODE_REF/OPENCODE_VERSION arg names, so a whole-script search can be
    satisfied by the wrong lane's value (WI#303 review)."""
    blocks: dict[str, str] = {}
    for match in re.finditer(
        r"(?ms)^    (pebble|opencode2|opencode|kimi|lunardepth)\)\n(.*?)^        ;;", build_script
    ):
        blocks.setdefault(match.group(1), match.group(2))
    return blocks


def validate_worker_versions(errors: list[str]) -> None:
    """Cross-check worker version pins: Dockerfile ARG defaults, the build
    script's per-worker build_args and source_ref, and Kimi's committed npm
    lockfile must agree."""
    build_script = WORKER_BUILD_SCRIPT.read_text(encoding="utf-8")
    pebble_text = PEBBLE_DOCKERFILE.read_text(encoding="utf-8")
    opencode_text = OPENCODE_DOCKERFILE.read_text(encoding="utf-8")
    opencode2_text = OPENCODE2_DOCKERFILE.read_text(encoding="utf-8")
    kimi_text = KIMI_DOCKERFILE.read_text(encoding="utf-8")

    lock_path = ROOT / "pebble4lunarwing/upstream/Cargo.lock"
    lock_digest = extract_arg_default(pebble_text, "PEBBLE_LOCK_SHA256") or ""
    if not re.fullmatch(r"[0-9a-f]{64}", lock_digest):
        errors.append("Pebble Dockerfile must declare a reviewed PEBBLE_LOCK_SHA256 default")
    elif not lock_path.is_file() or hashlib.sha256(lock_path.read_bytes()).hexdigest() != lock_digest:
        errors.append("Pebble upstream Cargo.lock differs from the Dockerfile's reviewed SHA256")

    # WI#467: the opencode lane's committed models.dev snapshot is compiled
    # into the binary; its Dockerfile ARG pin must stay in sync with the file,
    # or a refreshed snapshot without the pin (or vice versa) only fails at
    # the protected candidate build.
    models_path = ROOT / "opencode4lunarwing" / "models-dev" / "api.json"
    models_digest = extract_arg_default(opencode_text, "MODELS_DEV_SNAPSHOT_SHA256") or ""
    if not re.fullmatch(r"[0-9a-f]{64}", models_digest):
        errors.append(
            "OpenCode Dockerfile must declare a reviewed MODELS_DEV_SNAPSHOT_SHA256 default"
        )
    elif not models_path.is_file() or hashlib.sha256(models_path.read_bytes()).hexdigest() != models_digest:
        errors.append(
            "opencode4lunarwing/models-dev/api.json differs from the Dockerfile's reviewed SHA256"
        )
    if models_path.is_file():
        errors.extend(models_dev_snapshot_errors(models_path))
    errors.extend(opencode_models_dev_build_errors(opencode_text))

    blocks = worker_case_blocks(build_script)
    canonical_pins = (
        ("pebble", "PEBBLE_REF", pebble_text, "PEBBLE_REF"),
        ("opencode", "OPENCODE_REF", opencode_text, "OPENCODE_REF"),
        ("opencode", "OPENCODE_VERSION", opencode_text, "OPENCODE_VERSION"),
        ("opencode2", "OPENCODE2_REF", opencode2_text, "OPENCODE_REF"),
        ("opencode2", "OPENCODE2_VERSION", opencode2_text, "OPENCODE_VERSION"),
        ("kimi", "KIMI_CODE_VERSION", kimi_text, "KIMI_CODE_VERSION"),
        # WI#1159: the kimi lane installs an npm tarball, so KIMI_CODE_VERSION
        # is a version and cannot be the commit pin. KIMI_SOURCE_REF carries
        # the commit the published tarball was built from.
        ("kimi", "KIMI_SOURCE_REF", kimi_text, "KIMI_SOURCE_REF"),
    )
    for worker, label, dockerfile_text, arg_name in canonical_pins:
        value = extract_arg_default(dockerfile_text, arg_name)
        block = blocks.get(worker)
        if not value:
            errors.append(f"worker Dockerfiles missing canonical {label} default")
        elif block is None:
            errors.append(f"build-worker-image.sh has no case block for worker {worker!r}")
        elif not re.search(rf"{arg_name}={re.escape(value)}\b", block):
            errors.append(
                f"build-worker-image.sh {worker} block {arg_name}={value!r} differs from the "
                f"Dockerfile {label} canonical declaration"
            )

    # The provenance-recording source_ref must match the reviewed pin too —
    # it lands in worker-inputs.sha256 but was historically never checked.
    # WI#1159: kimi's source_ref is the commit, so it is checked against
    # KIMI_SOURCE_REF rather than the npm version in KIMI_CODE_VERSION.
    for worker, label, dockerfile_text, arg_name in canonical_pins:
        if arg_name not in ("PEBBLE_REF", "OPENCODE_REF", "KIMI_SOURCE_REF"):
            continue
        value = extract_arg_default(dockerfile_text, arg_name) or ""
        block = blocks.get(worker) or ""
        match = re.search(r"(?m)^        source_ref=(\S+)$", block)
        if match is None:
            errors.append(f"build-worker-image.sh {worker} block must declare a source_ref")
        elif value and match.group(1) != value:
            errors.append(
                f"build-worker-image.sh {worker} source_ref {match.group(1)!r} differs from the "
                f"Dockerfile {label} canonical declaration"
            )

    # MR !1627 review HE-7, broadened by MR !1644 review HN-7: a
    # DEBIAN_SNAPSHOT build-arg or env override at image build time silently
    # detaches the CI_DEBIAN_SNAPSHOT tie (which binds only the Dockerfile
    # ARG default) from the snapshot the published image really builds with.
    # The guard covered one case block of one file; it now refuses the token
    # in every worker-image build entrypoint — the whole
    # build-worker-image.sh (shared post-case build_args and build_image()
    # included), mt-admin's tenant build, the harness compose file, and the
    # kimi worker's own docker-compose.yml, whose build.args take the same
    # override (MR !1665 review IF-3).
    for label, path in (
        ("build-worker-image.sh", WORKER_BUILD_SCRIPT),
        (
            "ic/scripts/mt-admin-lib/05-tenant-build.sh",
            ROOT / "ic" / "scripts" / "mt-admin-lib" / "05-tenant-build.sh",
        ),
        ("tests/docker-compose.test.yml", ROOT / "tests" / "docker-compose.test.yml"),
        (
            "kimicode4lunarwing/docker-compose.yml",
            ROOT / "kimicode4lunarwing" / "docker-compose.yml",
        ),
    ):
        if not path.is_file():
            errors.append(
                f"{label} missing; cannot guard against a DEBIAN_SNAPSHOT build override"
            )
        elif "DEBIAN_SNAPSHOT" in path.read_text(encoding="utf-8"):
            errors.append(
                f"{label} must not reference DEBIAN_SNAPSHOT; a build-arg or env "
                "override at image build time would detach the CI_DEBIAN_SNAPSHOT "
                "tie from the Dockerfile ARG default"
            )

    for worker, label, dockerfile_text, arg_name in canonical_pins:
        if arg_name not in ("OPENCODE_REF", "PEBBLE_REF", "KIMI_SOURCE_REF"):
            continue
        value = extract_arg_default(dockerfile_text, arg_name) or ""
        if not re.fullmatch(r"[0-9a-f]{40}", value):
            errors.append(f"{label} must pin a full 40-hex-char commit, got {value!r}")

    kimi_version = extract_arg_default(kimi_text, "KIMI_CODE_VERSION") or ""
    if not KIMI_CLI_LOCK.is_file():
        errors.append("kimicode4lunarwing/kimi-cli/package-lock.json missing")
    else:
        try:
            lock = json.loads(KIMI_CLI_LOCK.read_text(encoding="utf-8"))
            pinned = lock.get("packages", {}).get("", {}).get("dependencies", {}).get(
                KIMI_PACKAGE
            )
        except json.JSONDecodeError:
            pinned = None
            errors.append("kimicode4lunarwing/kimi-cli/package-lock.json is not valid JSON")
        if pinned != kimi_version:
            errors.append(
                "kimi-cli/package-lock.json pins @moonshot-ai/kimi-code "
                f"{pinned!r} != Dockerfile KIMI_CODE_VERSION {kimi_version!r}"
            )

    # WI#1200: pebble was the only lane whose runtime stage never re-declared
    # its upstream pin, so the image carried no recoverable commit.
    errors.extend(pebble_source_ref_stage_errors(pebble_text))
    errors.extend(pebble_source_ref_label_errors(pebble_text))
    errors.extend(kimi_source_ref_stage_errors(kimi_text))
    errors.extend(kimi_source_ref_label_errors(kimi_text))
    errors.extend(kimi_source_ref_gate_errors(kimi_text))
    errors.extend(
        kimi_source_ref_map_errors(
            kimi_version,
            extract_arg_default(kimi_text, "KIMI_SOURCE_REF") or "",
        )
    )


def validate_lunardepth_versions(errors: list[str]) -> None:
    dockerfile = LUNARDEPTH_DOCKERFILE.read_text(encoding="utf-8")
    build_script = WORKER_BUILD_SCRIPT.read_text(encoding="utf-8")
    block = worker_case_blocks(build_script).get("lunardepth")
    expected = {
        "LUNARDEPTH_REPOSITORY": "https://git.lunarwing.org/lunarwing/lunardepth.git",
        "LUNARDEPTH_REF": "8f89753706848b079ed39820c8e6f49ec3fe456e",
        "LUNARDEPTH_COMPATIBILITY_REF": "17aef23e05cc074c8621d38d159d77d25cb348ca",
        "LUNARDEPTH_MODEL_ROUTING_REF": "8c610180c84a2f4c27fb2958e6e7dab9e48d476b",
        "LUNARDEPTH_PROFILE_SCHEMA_VERSION": "1",
    }
    for name, value in expected.items():
        if f"ARG {name}={value}" not in dockerfile:
            errors.append(f"LunarDepth Dockerfile must declare {name}={value}")
        if block is None or f"{name}={value}" not in block:
            errors.append(f"build-worker-image.sh LunarDepth block must carry {name}={value}")
    if block is None or "source_ref=8f89753706848b079ed39820c8e6f49ec3fe456e" not in block:
        errors.append("build-worker-image.sh LunarDepth source_ref must equal LUNARDEPTH_REF")
    if "pnpm@11.7.0" not in dockerfile or "22.23.4-bookworm-slim" not in dockerfile:
        errors.append("LunarDepth Node/pnpm pins drifted")
    if "RUN --network=none set -eu" not in dockerfile:
        errors.append("LunarDepth network-isolated split-role smoke is missing")
    if "USER 10005:10005" not in dockerfile or "USER 0:0" in dockerfile:
        errors.append("LunarDepth final identity must be non-root 10005:10005")
    if not block:
        return
    input_match = re.search(r"input_files='([^']*)'", block, re.DOTALL)
    if input_match is None:
        errors.append("build-worker-image.sh LunarDepth input inventory is missing")
        return
    inputs = input_match.group(1).splitlines()
    for path in inputs:
        if not (ROOT / path).is_file():
            errors.append(f"LunarDepth build input {path} is missing")
    listed = set(inputs)
    for path in (ROOT / "lunardepth4lunarwing/scripts").glob("*.ts"):
        relative = path.relative_to(ROOT).as_posix()
        if relative not in listed:
            errors.append(f"LunarDepth TypeScript input {relative} is not in the build inventory")
    if "export_file=" not in build_script:
        errors.append("LunarDepth candidate must export its rootfs")


def proxy_tool_names_from_rust(text: str) -> set[str] | None:
    """Extract the daemon's PROXY_TOOL_ALLOWLIST entries; None when the const
    is not declared in the pinned shape (fail closed). Line comments inside
    the const body are stripped first so a quoted name in prose cannot widen
    or mask the set."""
    match = re.search(r"const PROXY_TOOL_ALLOWLIST: &\[&str\] = &\[(.*?)\];", text, re.DOTALL)
    if match is None:
        return None
    body = "\n".join(line.split("//", 1)[0] for line in match.group(1).splitlines())
    return set(re.findall(r'"([^"]+)"', body))


def validate_proxy_tool_set_sync(errors: list[str]) -> None:
    """MR !1780 review LM-5 (run 171): mt-admin's operator boundary and the
    daemon must agree on the WI#324 phase-1 proxied-tool set. The shell list
    (EXTERNAL_WORKER_PROXY_TOOLS in mt-admin's 09-worker-config.sh) mirrors
    the daemon's PROXY_TOOL_ALLOWLIST (ic/src/orchestrator/external_worker.rs)
    by hand, and nothing kept them in sync: a daemon set widened without the
    shell catching up is refused at the operator boundary (the grant can never
    be issued), and a daemon set narrowed without the shell catching up writes
    a grant the daemon strips at load. Both drift silently without this
    cross-check."""
    shell_names: set[str] | None = None
    if not MT_ADMIN_WORKER_CONFIG.is_file():
        errors.append(
            "ic/scripts/mt-admin-lib/09-worker-config.sh missing; cannot verify the "
            "EXTERNAL_WORKER_PROXY_TOOLS / PROXY_TOOL_ALLOWLIST sync"
        )
    else:
        match = re.search(
            r'(?m)^EXTERNAL_WORKER_PROXY_TOOLS="([^"]*)"$',
            MT_ADMIN_WORKER_CONFIG.read_text(encoding="utf-8"),
        )
        if match is None:
            errors.append(
                "09-worker-config.sh no longer declares EXTERNAL_WORKER_PROXY_TOOLS as a "
                "plain double-quoted space-separated list"
            )
        else:
            names = match.group(1).split()
            duplicates = sorted({name for name in names if names.count(name) > 1})
            if duplicates:
                errors.append(f"EXTERNAL_WORKER_PROXY_TOOLS has duplicate entries: {duplicates}")
            shell_names = set(names)

    daemon_names: set[str] | None = None
    if not EXTERNAL_WORKER_SOURCE.is_file():
        errors.append(
            "ic/src/orchestrator/external_worker.rs missing; cannot verify the "
            "EXTERNAL_WORKER_PROXY_TOOLS / PROXY_TOOL_ALLOWLIST sync"
        )
    else:
        daemon_names = proxy_tool_names_from_rust(
            EXTERNAL_WORKER_SOURCE.read_text(encoding="utf-8")
        )
        if daemon_names is None:
            errors.append(
                "external_worker.rs no longer declares PROXY_TOOL_ALLOWLIST as "
                "'const PROXY_TOOL_ALLOWLIST: &[&str] = &[...]'"
            )

    if shell_names is None or daemon_names is None:
        return
    missing = sorted(daemon_names - shell_names)
    if missing:
        errors.append(
            f"EXTERNAL_WORKER_PROXY_TOOLS is missing daemon tools {missing}: a widened "
            "PROXY_TOOL_ALLOWLIST would be refused at the operator boundary"
        )
    extra = sorted(shell_names - daemon_names)
    if extra:
        errors.append(
            f"EXTERNAL_WORKER_PROXY_TOOLS has tools absent from PROXY_TOOL_ALLOWLIST {extra}: "
            "the grant would be written and then stripped at daemon load"
        )


def worker_input_files(block: str) -> list[str]:
    """Extract a worker case block's input_files list (quoted multi-line or
    bare single-line form)."""
    match = re.search(r"(?m)^        input_files='([^']*)'$", block)
    if match is not None:
        return match.group(1).split("\n")
    match = re.search(r"(?m)^        input_files=(\S+)$", block)
    if match is not None:
        return [match.group(1)]
    return []


def input_files_assignments(build_script: str) -> int:
    """Count assignment lines, including export/declare/readonly and +=."""
    count = 0
    for line in build_script.splitlines():
        if "=" not in line or line.lstrip().startswith("#"):
            continue
        head = line.strip().split("=", 1)[0].split()
        if head and head[-1].rstrip("+") == "input_files":
            count += 1
    return count


def opencode_builder_script_inputs(text: str) -> set[str]:
    """Literal local COPY scripts/<file> sources in the first (builder) stage.

    Handle shell/JSON COPY forms, options and continuations using the existing
    logical-instruction reader. Directory/glob COPY completeness is outside
    this narrow provenance check; cross-stage sources are not checkout files.
    This is not a replacement for the BuildKit-parser Dockerfile policy gate.
    """
    inputs: set[str] = set()
    stage = -1
    for instruction in dockerfile_instructions(text, preserve_args=True):
        if instruction.startswith("FROM "):
            stage += 1
        if stage != 0 or not instruction.startswith("COPY "):
            continue
        for source in dockerfile_copy_paths(instruction) or []:
            path = pathlib.PurePosixPath(source)
            if (len(path.parts) > 1 and path.parts[0] == "scripts"
                    and not source.endswith("/") and not any(char in source for char in "*?[")):
                inputs.add(path.as_posix())
    return inputs


def dockerfile_local_copy_sources(text: str, context: str) -> set[str]:
    """Literal local COPY sources under `context/`, from every stage.

    Unlike opencode_builder_script_inputs this is not limited to the builder
    stage's scripts/: the pebble lane ships its launchers and config in the
    runtime stage, and its builder stage COPYs the whole src tree, so every
    file beneath it is an input. Cross-stage/cross-image (`--from=`) sources
    are not checkout files; globs and paths outside the context carry no
    per-file identity here. Shell and JSON COPY forms, options and
    continuations come from the shared logical-instruction reader.
    """
    sources: set[str] = set()
    prefix = f"{context}/"
    for instruction in dockerfile_instructions(text, preserve_args=True):
        if not instruction.startswith("COPY "):
            continue
        for source in dockerfile_copy_paths(instruction) or []:
            normalized = source.removeprefix("./")
            if not normalized.startswith(prefix):
                continue
            if ".." in pathlib.PurePosixPath(normalized).parts:
                continue
            if any(char in source for char in "*?["):
                continue
            sources.add(normalized)
    return sources


def dockerfile_copy_paths(instruction: str) -> list[str] | None:
    """Source paths of one COPY instruction, or None when it is not local.

    Cross-stage and cross-image (`--from=`) sources are not checkout files.
    Options, shell and JSON forms all come from the shared logical-instruction
    reader, and a malformed instruction fails closed.
    """
    arguments = instruction.removeprefix("COPY ")
    while arguments.startswith("--"):
        option, *rest = arguments.split(maxsplit=1)
        arguments = rest[0] if rest else ""
        if option == "--":
            break
        if option.startswith("--from="):
            # BuildKit dispatches an empty From to the local build context.
            # Reject it rather than dropping a required manifest row.
            try:
                stage = shlex.split(option)
            except ValueError:
                raise ValueError("unsupported COPY --from: use one name without whitespace") from None
            if stage == ["--from="]:
                raise ValueError("empty COPY --from")
            return None
    if arguments.startswith("["):
        try:
            paths = json.loads(arguments)
        except ValueError as exc:
            raise ValueError(f"COPY JSON form does not parse: {exc}") from None
    else:
        # shlex would otherwise remove a literal backslash before the
        # unsupported-source check, including after the option terminator.
        if "\\" in arguments:
            raise ValueError("unsupported local COPY source or destination: literal backslash")
        paths = shlex.split(arguments)
    if (
        not isinstance(paths, list)
        or len(paths) < 2
        or not all(isinstance(path, str) for path in paths)
    ):
        raise ValueError("COPY must have source paths and a destination")
    return paths[:-1]


def dockerfile_copy_input_files(source: str) -> list[str]:
    """Repo-relative files a literal COPY source ships from the checkout.

    A directory source ships every file beneath it, which is how the pebble
    bridge tree arrives; checking only the directory would let a new module
    fall outside the manifest. `target` subtrees are local build output, not
    checkout inputs (CI checkouts are clean). A missing source cannot be
    recorded and fails the build itself, so it contributes nothing here.
    """
    path = ROOT / source
    if path.is_file():
        return [source]
    if not path.is_dir():
        return []
    source_depth = len(pathlib.PurePosixPath(source).parts)
    inputs: list[str] = []
    for child in sorted(path.rglob("*")):
        if not child.is_file():
            continue
        relative = child.relative_to(ROOT)
        if "target" in relative.parts[source_depth:]:
            continue
        inputs.append(relative.as_posix())
    return inputs


def context_local_copy_sources(text: str, context: str) -> set[str]:
    """Repo-relative local COPY sources, resolved against the lane's own
    build context instead of the repository root.

    The OpenCode lanes build from their own directory (`--local
    context=$CI_PROJECT_DIR/opencode4lunarwing`), so every local source is
    context-relative and the pebble-prefixed reader cannot see them. A leading
    slash refers to the context root. Accept literal paths and simple `*`/`?`
    patterns; reject forms we cannot expand reliably before looking up files.
    """
    base = pathlib.PurePosixPath(context)
    sources: set[str] = set()
    for instruction in dockerfile_instructions(text, preserve_args=True):
        if not instruction.startswith("COPY "):
            continue
        for source in dockerfile_copy_paths(instruction) or []:
            relative = pathlib.PurePosixPath(source.lstrip("/"))
            # BuildKit normalizes parents within the context and expands
            # variables. Python and Go also disagree on patterns like [^Z].
            # Treating these as unmatched paths would silently omit hashes.
            if ".." in relative.parts or any(token in source for token in ("[", "]", "**", "$", "\\")):
                raise ValueError(
                    f"unsupported local COPY source {source!r}; use a path from the "
                    "context root with only '*' and '?' as wildcards"
                )
            sources.add((base / relative).as_posix())
    return sources


def context_copy_input_files(source: str) -> list[str]:
    """Files a context-relative COPY source ships, excluding local build output.

    The source is already repo-relative and confined to the lane's build
    context. Expand `*` and `?` within path components, then collect each
    matching file or directory tree. `target` and `node_modules` subtrees
    are local build output or an installed dependency tree and
    `__pycache__`/bytecode is a local artefact, never a checked-in input. A
    git-ignored file cannot reach a clean CI checkout either, so it is
    dropped when git can answer; the ci-config lint image ships no git binary,
    and the named subtrees already cover what such a checkout leaves behind.
    """
    depth = len(pathlib.PurePosixPath(source).parts)
    candidates: list[str] = []
    for child in sorted(ROOT.glob(source)):
        candidates.extend(context_copy_tree(child, depth))
    ignored = git_ignored_paths(set(candidates))
    return [candidate for candidate in candidates if candidate not in ignored]


def context_copy_tree(path: pathlib.Path, depth: int) -> list[str]:
    """Repo-relative inputs one resolved COPY source ships.

    A file ships itself; a directory ships every file beneath it. Neither
    local build output nor bytecode is a checked-in input.
    """
    if path.is_file():
        return [path.relative_to(ROOT).as_posix()]
    if not path.is_dir():
        return []
    candidates: list[str] = []
    for child in sorted(path.rglob("*")):
        if not child.is_file():
            continue
        relative = child.relative_to(ROOT)
        if {"target", "node_modules", "__pycache__"} & set(relative.parts[depth:]):
            continue
        if relative.suffix in {".pyc", ".pyo", ".pyd"}:
            continue
        candidates.append(relative.as_posix())
    return candidates


def git_ignored_paths(paths: set[str]) -> set[str]:
    """Which of `paths` git excludes; an empty set when git cannot answer."""
    if not paths:
        return set()
    try:
        result = subprocess.run(
            ["git", "check-ignore", "-z", "--stdin"],
            cwd=ROOT,
            input="\0".join(sorted(paths)) + "\0",
            capture_output=True,
            text=True,
            check=False,
        )
    except (FileNotFoundError, NotADirectoryError):
        return set()
    if result.returncode not in (0, 1):
        return set()
    return {path for path in result.stdout.split("\0") if path}


def opencode_context_copy_errors(worker: str, context: str, entries: list[str]) -> list[str]:
    """Every local file the lane's Dockerfile copies, and the Dockerfile
    itself, must be in the manifest.

    The Dockerfile is a build input in its own right, not a copy of itself:
    dropping it from `input_files` leaves the hash loop with no row for the
    recipe that produced the image, and `promote-worker-image.py` carries the
    remaining hashes through without noticing.
    """
    dockerfile = ROOT / context / "Dockerfile"
    if not dockerfile.is_file():
        return []  # missing listed files are reported by the caller
    try:
        sources = context_local_copy_sources(dockerfile.read_text(encoding="utf-8"), context)
    except ValueError as exc:
        return [f"{worker} cannot inspect Dockerfile COPY inputs: {exc}"]
    required = {path for source in sources for path in context_copy_input_files(source)}
    required.add(f"{context}/Dockerfile")
    return [
        f"{worker} worker-inputs manifest omits Dockerfile COPY input {path!r}"
        for path in sorted(required - set(entries))
    ]


def opencode_builder_copy_errors(worker: str, context: str, entries: list[str]) -> list[str]:
    """Every literal builder COPY scripts/<file> input must be in the manifest."""
    dockerfile = ROOT / context / "Dockerfile"
    if not dockerfile.is_file():
        return []  # missing listed files are reported by the caller
    try:
        builder_scripts = opencode_builder_script_inputs(dockerfile.read_text(encoding="utf-8"))
    except ValueError as exc:
        return [f"{worker} cannot inspect builder COPY inputs: {exc}"]
    errors: list[str] = []
    for source in sorted(builder_scripts):
        required = f"{context}/{source}"
        if required not in entries:
            errors.append(
                f"{worker} worker-inputs manifest omits builder COPY input {required!r}"
            )
    return errors


def dockerfile_copy_errors(worker: str, context: str, entries: list[str]) -> list[str]:
    """Every literal local Dockerfile COPY source must be in the manifest."""
    dockerfile = ROOT / context / "Dockerfile"
    if not dockerfile.is_file():
        return []  # missing listed files are reported by the caller
    try:
        sources = dockerfile_local_copy_sources(dockerfile.read_text(encoding="utf-8"), context)
    except ValueError as exc:
        return [f"{worker} cannot inspect Dockerfile COPY inputs: {exc}"]
    errors: list[str] = []
    for source in sorted(sources):
        for required in dockerfile_copy_input_files(source):
            if required not in entries:
                errors.append(
                    f"{worker} worker-inputs manifest omits Dockerfile COPY input {required!r}"
                )
    return errors


def kimi_test_sources(package: pathlib.Path) -> set[str]:
    """Map literal node --test suite arguments back to bridge sources."""
    try:
        metadata = json.loads(package.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return set()  # npm owns malformed package metadata
    scripts = metadata.get("scripts") if isinstance(metadata, dict) else None
    test = scripts.get("test") if isinstance(scripts, dict) else None
    if not isinstance(test, str):
        return set()

    sources = set()
    for segment in _shell_segments(_shell_tokens(test)):
        command = _command_word(segment)
        if not command or posixpath.basename(command[0]) != "node" or "--test" not in command:
            continue
        for arg in command[command.index("--test") + 1:]:
            if arg.endswith("_test.js") and not arg.startswith("--"):
                sources.add(f"kimicode4lunarwing/scripts/{posixpath.normpath(arg)[:-3]}.ts")
    return sources


def validate_worker_input_manifest(errors: list[str]) -> None:
    """The worker-inputs manifest is the promotion evidence of what went
    into a candidate image (CY-4: build-executed scripts must hash into it).

    Every listed entry must be a safe relative path that exists under the
    repo root — a missing file would otherwise only fail at the manual
    protected candidate build (sha256sum under `set -eu`). Each worker must
    assign input_files exactly once, with no assignments outside the worker
    blocks (IL-3): the shell must hash the same list this check inspects.
    For kimi, whose Dockerfile builder stage compiles `scripts/*.ts` and
    runs the named bridge tests, the manifest must additionally
    cover the fixed build-read set and every on-disk scripts/*.ts, so the Dockerfile's
    `COPY scripts/*.ts` glob cannot silently outgrow the recorded inputs.
    Both OpenCode lanes require the Dockerfile and the local COPY inputs of
    every stage, in addition to the literal builder scripts/<file> check.
    For pebble, whose hand-maintained per-file list had already drifted from
    its Dockerfile, every literal local COPY source under the context in any
    stage must be listed — including every file beneath a directory source
    such as the builder's src tree (WI#806).
    The on-disk glob reads the working tree; CI checkouts are clean, so an
    untracked scratch .ts only ever fails a local run."""
    build_script = WORKER_BUILD_SCRIPT.read_text(encoding="utf-8")
    blocks = worker_case_blocks(build_script)
    assignments = input_files_assignments(build_script)
    if assignments != len(blocks):
        errors.append(
            "build-worker-image.sh must assign input_files exactly once per worker "
            f"block ({len(blocks)}), found {assignments}; a reassignment can change "
            "the hashed manifest behind this check"
        )
    for worker in WORKER_NAMES:
        block = blocks.get(worker)
        if block is None:
            continue  # validate_worker_versions already reports the missing block
        if input_files_assignments(block) != 1:
            errors.append(
                f"build-worker-image.sh {worker} block must assign input_files exactly once"
            )
        entries = [entry for entry in worker_input_files(block) if entry]
        if not entries:
            errors.append(
                f"build-worker-image.sh {worker} block must declare a non-empty "
                "input_files manifest"
            )
            continue
        for entry in entries:
            if safe_relative_path(entry) is None:
                errors.append(
                    f"build-worker-image.sh {worker} input {entry!r} is not a "
                    "safe relative path"
                )
            elif not (ROOT / entry).is_file():
                errors.append(
                    f"build-worker-image.sh {worker} input {entry!r} does not exist"
                )
        builder_context = OPENCODE_BUILD_CONTEXTS.get(worker)
        if builder_context is not None:
            errors.extend(opencode_builder_copy_errors(worker, builder_context, entries))
        copy_context = DOCKERFILE_BUILD_CONTEXTS.get(worker)
        if copy_context is not None:
            errors.extend(dockerfile_copy_errors(worker, copy_context, entries))
        context_lane = OPENCODE_CONTEXT_COPY_LANES.get(worker)
        if context_lane is not None:
            errors.extend(opencode_context_copy_errors(worker, context_lane, entries))
    kimi_block = blocks.get("kimi")
    if kimi_block is None:
        return
    kimi_inputs = set(worker_input_files(kimi_block))
    for required in KIMI_BUILD_INPUT_CORE:
        if required not in kimi_inputs:
            errors.append(
                f"kimi worker-inputs manifest omits build-read input {required!r}"
            )
    scripts_dir = ROOT / "kimicode4lunarwing" / "scripts"
    for source in sorted(scripts_dir.glob("*.ts")):
        relative = source.relative_to(ROOT).as_posix()
        if relative not in kimi_inputs:
            errors.append(
                f"kimi worker-inputs manifest omits {relative!r}; the Dockerfile's "
                "COPY scripts/*.ts makes every bridge source a build input"
            )
    # Also diagnose stale suite names that have no corresponding .ts file
    # for the glob above to find. The source-ref verifier runs separately.
    lane_package = ROOT / "kimicode4lunarwing" / "scripts" / "package.json"
    for relative in sorted(kimi_test_sources(lane_package) - kimi_inputs):
        errors.append(
            f"kimi worker-inputs manifest omits {relative!r}; the in-build "
            "`npm test` names its compiled suite"
        )


def git_tracked_lockfiles() -> set[str] | None:
    """Cargo.lock paths git tracks, or None when git truth is unavailable.

    `git ls-files` is the same truth the runner's clean checkout provides. A
    filesystem glob instead also sees untracked scratch checkouts such as the
    developer-local `.cargo/git/checkouts/*` caches (run-230 OX-4), which
    turned a dirty checkout red while CI stayed green.
    """
    try:
        result = subprocess.run(
            ["git", "ls-files", "-z"], cwd=ROOT, capture_output=True, text=True, check=False
        )
    except (FileNotFoundError, NotADirectoryError):
        return None
    if result.returncode != 0:
        # No repository (fixtures and scratch trees) — the caller falls back
        # to the glob, which is the same truth where git cannot speak.
        return None
    return {
        path
        for path in result.stdout.split("\0")
        if path and (path == "Cargo.lock" or path.endswith("/Cargo.lock"))
    }


def collect_tracked_lockfiles() -> set[str]:
    tracked = git_tracked_lockfiles()
    if tracked is None:
        tracked = set()
        for lockfile in ROOT.glob("**/Cargo.lock"):
            tracked.add(lockfile.relative_to(ROOT).as_posix())
    return {relative for relative in tracked if not relative.startswith("ic/vendor/")}


def safe_relative_path(path: object) -> str | None:
    """Reject absolute or repository-escaping paths before any filesystem use."""
    if not isinstance(path, str) or not path:
        return None
    normalized = pathlib.PurePosixPath(path)
    if normalized.is_absolute() or ".." in normalized.parts:
        return None
    return path


def validate_build_inputs(data: dict, merged: dict, errors: list[str]) -> dict[str, str]:
    """Lock-only build overrides are inputs, not standalone Cargo roots."""
    inputs = data.get("build_inputs", [])
    if not isinstance(inputs, list):
        errors.append(".gitlab/deliverables.json build_inputs must be a list")
        return {}
    consumers = {entry.get("name"): entry for entry in data.get("deliverables", [])}
    seen_names = set(consumers)
    lockfiles: dict[str, str] = {}
    required = ("name", "kind", "owner", "consumer", "lockfile", "dockerfile", "ci", "triggers")
    for entry in inputs:
        if not isinstance(entry, dict):
            errors.append("build input entry must be a JSON object")
            continue
        name = entry.get("name", "<unnamed>")
        for key in required:
            if key not in entry:
                errors.append(f"build input {name!r} missing key {key!r}")
        if name in seen_names:
            errors.append(f"build input {name!r} is declared twice")
        seen_names.add(name)
        if entry.get("kind") != "cargo-lock-override":
            errors.append(f"build input {name!r} has unknown kind {entry.get('kind')!r}")
        if not isinstance(entry.get("owner"), str) or not entry["owner"]:
            errors.append(f"build input {name!r} must declare an owner")
        consumer = consumers.get(entry.get("consumer"), {})
        if consumer.get("status") != "production":
            errors.append(f"build input {name!r} must reference a production consumer")
        for key in ("lockfile", "dockerfile"):
            safe = safe_relative_path(entry.get(key))
            if safe is None or not (ROOT / safe).is_file():
                errors.append(f"build input {name!r} {key} is missing or unsafe")
        lockfile = entry.get("lockfile")
        if isinstance(lockfile, str):
            if not lockfile.endswith("/Cargo.lock"):
                errors.append(f"build input {name!r} must classify a Cargo.lock")
            if lockfile in lockfiles:
                errors.append(f"build input {name!r} repeats lockfile {lockfile}")
            lockfiles[lockfile] = name
        dockerfile = safe_relative_path(entry.get("dockerfile"))
        if dockerfile is not None and (ROOT / dockerfile).is_file() and isinstance(lockfile, str):
            text = (ROOT / dockerfile).read_text(encoding="utf-8")
            if not re.search(rf"^COPY\s+{re.escape(lockfile)}\s", text, re.MULTILINE):
                errors.append(f"build input {name!r} is not copied by its Dockerfile")
        ci = entry.get("ci", [])
        if not isinstance(ci, list) or "ci-config" not in ci:
            errors.append(f"build input {name!r} must declare ci-config coverage")
        else:
            for job in ci:
                if not isinstance(job, str) or job not in merged or job.startswith("."):
                    errors.append(f"build input {name!r} references unknown CI job {job!r}")
            if not any(extends_template(merged.get(job), ".worker-candidate") for job in ci if isinstance(job, str)):
                errors.append(f"build input {name!r} must declare worker-candidate coverage")
            if "standalone-deliverables" in ci:
                errors.append(f"build input {name!r} has no standalone Cargo manifest")
        triggers = entry.get("triggers", [])
        if not isinstance(triggers, list) or not any(
            isinstance(pattern, str) and isinstance(lockfile, str)
            and fnmatch.fnmatchcase(lockfile, pattern) for pattern in triggers
        ):
            errors.append(f"build input {name!r} triggers must cover its lockfile")
    return lockfiles


def validate_tool_compile_coverage(merged: dict, errors: list[str]) -> None:
    """Every registry tool must name a blocking job that compiles it (WI#809).

    The registry is what a tenant build compiles (``ic/scripts/build-wasm-extensions.sh``
    walks ``ic/registry/tools/*.json``), so a tool that no CI job compiles is
    first seen broken at a tenant build. Each registry source directory must
    resolve to a production deliverable, and that deliverable's ``ci`` list
    must name a non-optional job whose effective script either builds that
    directory or runs the plan-driven ``wasm-tools-check.py`` runner — which
    selects its crates from the same ``ci`` field, so the two cannot drift.
    """
    if not WASM_TOOL_REGISTRY.is_dir():
        errors.append(f"tool registry missing: {WASM_TOOL_REGISTRY.relative_to(ROOT)}")
        return
    if not DELIVERABLES.is_file():
        errors.append(".gitlab/deliverables.json missing")
        return
    try:
        data = json.loads(DELIVERABLES.read_text(encoding="utf-8"))
    except json.JSONDecodeError as error:
        errors.append(f".gitlab/deliverables.json is not valid JSON: {error}")
        return
    entries = [entry for entry in data.get("deliverables", []) if isinstance(entry, dict)]
    by_directory: dict[pathlib.Path, dict] = {}
    for entry in entries:
        manifest = safe_relative_path(entry.get("manifest"))
        if manifest is None:
            continue
        by_directory[(ROOT / manifest).parent.resolve()] = entry

    for registry_path in sorted(WASM_TOOL_REGISTRY.glob("*.json")):
        try:
            registry_entry = json.loads(registry_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as error:
            errors.append(f"tool registry {registry_path.name} unreadable: {error}")
            continue
        source = registry_entry.get("source")
        if not isinstance(source, dict) or not isinstance(source.get("dir"), str):
            errors.append(f"tool registry {registry_path.name} has no source.dir")
            continue
        tool_name = registry_entry.get("name") or registry_path.stem
        directory = (ROOT / "ic" / source["dir"]).resolve()
        deliverable = by_directory.get(directory)
        if deliverable is None:
            errors.append(
                f"registry tool {tool_name!r} source dir {source['dir']!r} has no "
                ".gitlab/deliverables.json entry"
            )
            continue
        name = deliverable.get("name", "<unnamed>")
        if deliverable.get("status") != "production":
            # Fixtures and staging ports are deliberately unbuilt; only what
            # ships must be compiled by a gate.
            continue
        ci = deliverable.get("ci")
        if not isinstance(ci, list) or not ci:
            errors.append(f"production tool deliverable {name!r} must declare a CI job")
            continue
        if not any(compiling_job_covers(job, source["dir"], merged) for job in ci if isinstance(job, str)):
            errors.append(
                f"production tool deliverable {name!r} (registry {tool_name!r}) names no "
                "blocking CI job that compiles it; add "
                f"{WASM_TOOL_PLAN_JOB!r} to its ci list"
            )


def validate_standalone_compile_coverage(merged: dict, errors: list[str]) -> None:
    """Production crates in the standalone lane must have a compiling gate.

    A production sidecar (manifest under ``projects/``) that drops the
    ``standalone-deliverables`` opt-in is an error, not a skip: otherwise a
    config edit silently removes it from this gate (WI#988).
    """
    if not DELIVERABLES.is_file():
        errors.append(".gitlab/deliverables.json missing")
        return
    try:
        data = json.loads(DELIVERABLES.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        errors.append(f".gitlab/deliverables.json is unreadable: {error}")
        return
    for entry in data.get("deliverables", []):
        if not isinstance(entry, dict) or entry.get("status") != "production":
            continue
        name = entry.get("name", "<unnamed>")
        manifest = safe_relative_path(entry.get("manifest"))
        if manifest is None:
            continue
        sidecar_lane = is_standalone_sidecar_manifest(manifest)
        ci = entry.get("ci")
        if not isinstance(ci, list) or "standalone-deliverables" not in ci:
            if sidecar_lane:
                errors.append(
                    f"production standalone sidecar {name!r} must name "
                    f"'standalone-deliverables' in its ci list; without it the "
                    "crate drops out of the compile gate"
                )
            continue
        crate_dir = (ROOT / manifest).parent.relative_to(ROOT).as_posix()
        source_dir = posixpath.relpath(crate_dir, CARGO_CI_DIRECTORY)
        if not any(
            compiling_job_covers(job, source_dir, merged) or sidecar_plan_job_covers(job, merged)
            for job in ci
            if isinstance(job, str)
        ):
            errors.append(
                f"production standalone deliverable {name!r} names no blocking CI job "
                "that compiles it"
            )


def is_standalone_sidecar_manifest(manifest: str) -> bool:
    """True when the repository-relative manifest is in the sidecar lane."""
    return pathlib.PurePosixPath(manifest).parts[:1] == (STANDALONE_SIDECAR_MANIFEST_ROOT,)


def sidecar_plan_job_covers(job_name: str, merged: dict) -> bool:
    """Only the dedicated sidecar job gains the sidecar-plan exception."""
    if job_name != STANDALONE_SIDECAR_PLAN_JOB or job_name not in merged:
        return False
    effective = resolve_extends(merged.get(job_name), merged)
    if effective.get("allow_failure") is True or effective.get(EXTENDS_TRUNCATED_KEY):
        return False
    text = "\n".join(
        _script_text(effective.get(key)) for key in ("before_script", "script")
    )
    return STANDALONE_SIDECAR_PLAN_RUNNER in text


def compiling_job_covers(job_name: str, source_dir: str, merged: dict) -> bool:
    """True when ``job_name`` is a blocking job that compiles ``source_dir``.

    A job covers a tool when its extends-resolved ``before_script`` or
    ``script`` runs a cargo compile of that crate — from inside the crate's
    directory or with ``--manifest-path`` naming its manifest, directly or
    through ``cargo-ci.sh`` — or runs the WASM plan-driven runner, and only
    for a source that runner builds (a registry tool under
    ``ic/tools-src/``; WI#988). A path that only appears in the text (an
    ``echo``, a comment, a lone ``cd``) is not coverage (WI#825). Templates
    and missing jobs never count. The standalone sidecar runner has its own
    exception in ``sidecar_plan_job_covers`` so it cannot stand in for a
    tool's WASM build.
    """
    if job_name.startswith(".") or job_name not in merged:
        return False
    effective = resolve_extends(merged.get(job_name), merged)
    if effective.get("allow_failure") is True or effective.get(EXTENDS_TRUNCATED_KEY):
        return False
    text = "\n".join(
        _script_text(effective.get(key))
        for key in ("before_script", "script")
    )
    if WASM_TOOL_PLAN_RUNNER in text and wasm_runner_covers_source(source_dir):
        return True
    crate_dir = posixpath.normpath(posixpath.join("ic", source_dir))
    cwd = ""
    for line in text.splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        for segment in _shell_segments(_shell_tokens(stripped)):
            cwd = _shell_cwd_after(segment, cwd)
            if _segment_compiles_crate(segment, cwd, crate_dir):
                return True
    return False


def wasm_runner_covers_source(source_dir: str) -> bool:
    """True when the WASM plan runner builds the crate at ``source_dir``.

    ``source_dir`` is relative to ``ic/``. The runner builds only registry
    tool crates: a source under ``ic/tools-src/``, or one a registry entry
    reaches through a tracked symlink (``tools-src/gotify`` points at
    ``lunarwing-gotify-tool``). A sidecar or daemon crate never matches, so
    naming ``wasm-tools-check`` cannot stand in for its compile (WI#988).
    """
    crate_dir = pathlib.Path(
        posixpath.normpath(posixpath.join(CARGO_CI_DIRECTORY, source_dir))
    )
    resolved = (ROOT / crate_dir).resolve()
    tool_root = (ROOT / CARGO_CI_DIRECTORY / WASM_TOOL_SOURCE_ROOT).resolve()
    if resolved == tool_root or tool_root in resolved.parents:
        return True
    return resolved in wasm_tool_source_directories()


def wasm_tool_source_directories() -> set[pathlib.Path]:
    """Resolve every registry tool's source directory under ``ic/``.

    Unreadable entries contribute nothing: the WASM runner itself refuses an
    invalid registry, so a missing match only makes the coverage gate stricter.
    """
    directories: set[pathlib.Path] = set()
    if not WASM_TOOL_REGISTRY.is_dir():
        return directories
    for path in sorted(WASM_TOOL_REGISTRY.glob("*.json")):
        try:
            entry = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            continue
        if not isinstance(entry, dict):
            continue
        source = entry.get("source")
        if isinstance(source, dict) and isinstance(source.get("dir"), str):
            directories.add((ROOT / CARGO_CI_DIRECTORY / source["dir"]).resolve())
    return directories


def _shell_tokens(command: str) -> list[str]:
    """Split one shell command line into words and control operators."""
    lexer = shlex.shlex(command, posix=True, punctuation_chars=True)
    lexer.whitespace_split = True
    try:
        return list(lexer)
    except ValueError:
        # An unbalanced quote makes the command unreadable; it must never
        # count as coverage, so the line contributes no commands.
        return []


def _shell_segments(tokens: list[str]) -> list[list[str]]:
    """Split tokens at shell control operators (``&&``, ``;``, ``|``, ...)."""
    segments: list[list[str]] = [[]]
    for token in tokens:
        if token and set(token) <= SHELL_OPERATOR_CHARACTERS:
            segments.append([])
        else:
            segments[-1].append(token)
    return [segment for segment in segments if segment]


def _command_word(tokens: list[str]) -> list[str]:
    """Tokens from the command word on, dropping assignments and wrappers."""
    index = 0
    while index < len(tokens):
        token = tokens[index]
        if SHELL_ASSIGNMENT.match(token):
            index += 1
            continue
        name = posixpath.basename(token)
        if name in SHELL_PASSTHROUGH_WRAPPERS:
            index += 1
            continue
        wrapper = SHELL_WRAPPERS.get(name)
        if wrapper is None:
            break
        argument_options, positionals = wrapper
        index += 1
        while index < len(tokens) and tokens[index].startswith("-"):
            index += 2 if tokens[index] in argument_options else 1
        index += positionals
    return tokens[index:]


def _cargo_arguments(tokens: list[str], cwd: str) -> tuple[list[str], str] | None:
    """Cargo arguments for one command and the directory they resolve against.

    ``bash .gitlab/scripts/cargo-ci.sh`` yields its own arguments with ``ic/``
    as the base because the runner chdirs there; a direct ``cargo`` uses the
    shell's current directory. An inline ``bash -c`` script is opaque, so it
    never counts as coverage (WI#825).
    """
    command = _command_word(tokens)
    if not command:
        return None
    name = posixpath.basename(command[0])
    if name == "cargo":
        return command[1:], cwd
    if name == CARGO_CI_SCRIPT:
        return command[1:], CARGO_CI_DIRECTORY
    if name not in SHELLS:
        return None
    index = 1
    while index < len(command) and command[index].startswith("-"):
        if command[index] == "-c":
            return None
        index += 1
    if index >= len(command) or posixpath.basename(command[index]) != CARGO_CI_SCRIPT:
        return None
    return command[index + 1:], CARGO_CI_DIRECTORY


def _cargo_manifest(arguments: list[str]) -> tuple[bool, str]:
    """``(present, value)`` of ``--manifest-path``; value is "" when malformed."""
    for index, argument in enumerate(arguments):
        if argument == "--manifest-path":
            value = arguments[index + 1] if index + 1 < len(arguments) else ""
            return True, "" if value.startswith("-") else value
        if argument.startswith("--manifest-path="):
            return True, argument.split("=", 1)[1]
    return False, ""


def _resolve_script_path(path: str, base: str) -> str:
    """Resolve a script path against ``base`` ("" is the repository root)."""
    if not base or path.startswith(("/", "$")):
        return path
    return f"{base}/{path}"


def _names_ci_path(path: str, expected: str) -> bool:
    """True when ``path`` names ``expected``, allowing a variable/absolute prefix.

    A path without such a prefix is compared exactly against the repository
    relative ``expected``; ``$CI_PROJECT_DIR/ic/...`` or ``/builds/.../ic/...``
    matches when the whole remaining path is the expected one.
    """
    normalized = posixpath.normpath(path)
    if not normalized or normalized == ".":
        return False
    return normalized == expected or normalized.endswith(f"/{expected}")


def _segment_compiles_crate(tokens: list[str], cwd: str, crate_dir: str) -> bool:
    """True when one shell segment runs a cargo compile of ``crate_dir``."""
    invocation = _cargo_arguments(tokens, cwd)
    if invocation is None:
        return False
    arguments, base = invocation
    if not arguments or arguments[0] not in CARGO_COMPILE_SUBCOMMANDS:
        return False
    present, manifest = _cargo_manifest(arguments)
    if present:
        return bool(manifest) and _names_ci_path(
            _resolve_script_path(manifest, base), f"{crate_dir}/Cargo.toml"
        )
    return _names_ci_path(base, crate_dir)


def _shell_cwd_after(tokens: list[str], cwd: str) -> str:
    """The shell's working directory after one segment, following ``cd``."""
    command = _command_word(tokens)
    if len(command) < 2 or posixpath.basename(command[0]) != "cd":
        return cwd
    target = command[1]
    if target in ("-", "~") or target.startswith("~/"):
        return ""
    return _resolve_script_path(target, cwd)


def _script_text(script: object) -> str:
    if isinstance(script, str):
        return script
    if isinstance(script, list):
        return "\n".join(line for line in script if isinstance(line, str))
    return ""


def _gitlab_glob_regex(pattern: str) -> str:
    """Translate one GitLab `rules:changes` glob into a regular expression.

    GitLab matches these globs with Ruby's ``File.fnmatch`` and the flags
    ``FNM_PATHNAME | FNM_DOTMATCH | FNM_EXTGLOB``: ``*``, ``?`` and bracket
    classes never match ``/``, only a ``**/`` that starts a segment spans
    directories (zero or more), any other ``**`` is a plain ``*``, and ``\\``
    escapes the next character. Braces are expanded before this translation
    (see ``_glob_expand_braces``). A pattern with an unterminated ``[``
    matches nothing, as in Ruby.
    Python's ``fnmatch`` lets ``*`` cross ``/``, so ``dir/**`` looked as if
    it covered nested files when GitLab does not run the job for them
    (WI#809 review AIJ-1).
    """
    never = "(?!)"
    out: list[str] = []
    index = 0
    while index < len(pattern):
        char = pattern[index]
        at_segment_start = index == 0 or pattern[index - 1] == "/"
        if at_segment_start and pattern.startswith("**/", index):
            out.append("(?:[^/]*/)*")
            index += 3
        elif char == "*":
            out.append("[^/]*")
            index += 1
        elif char == "?":
            out.append("[^/]")
            index += 1
        elif char == "\\":
            if index + 1 >= len(pattern):
                return never
            out.append(re.escape(pattern[index + 1]))
            index += 2
        elif char == "[":
            end = _glob_bracket_end(pattern, index)
            if end is None:
                return never
            body = pattern[index + 1:end]
            negate = body.startswith("!") or body.startswith("^")
            if negate:
                body = body[1:]
            if not body:
                return never
            items = []
            position = 0
            while position < len(body):
                if body[position] == "\\" and position + 1 < len(body):
                    items.append(re.escape(body[position + 1]))
                    position += 2
                elif body[position] == "-" and 0 < position < len(body) - 1:
                    items.append("-")
                    position += 1
                else:
                    items.append(re.escape(body[position]))
                    position += 1
            members = "".join(items)
            if any(operator in members for operator in ("--", "&&", "~~", "||")):
                # Python reserves these for set operations; refuse rather
                # than guess (fails closed).
                return never
            out.append("(?!/)[" + ("^" if negate else "") + members + "]")
            index = end + 1
        else:
            out.append(re.escape(char))
            index += 1
    return "".join(out)


def _glob_bracket_end(pattern: str, start: int) -> int | None:
    """Index of the `]` closing the class opened at `start`, or None."""
    position = start + 1
    if position < len(pattern) and pattern[position] in "!^":
        position += 1
    while position < len(pattern):
        if pattern[position] == "\\":
            position += 2
            continue
        if pattern[position] == "]":
            return position
        position += 1
    return None


def _glob_brace_end(pattern: str, start: int) -> int | None:
    """Index of the `}` closing the brace opened at `start`, or None."""
    depth = 0
    position = start
    while position < len(pattern):
        if pattern[position] == "\\":
            position += 2
            continue
        if pattern[position] == "{":
            depth += 1
        elif pattern[position] == "}":
            depth -= 1
            if depth == 0:
                return position
        position += 1
    return None


def _glob_split_alternatives(body: str) -> list[str]:
    """Split a brace body at its top-level commas."""
    parts, depth, current, position = [], 0, "", 0
    while position < len(body):
        char = body[position]
        if char == "\\" and position + 1 < len(body):
            current += body[position:position + 2]
            position += 2
            continue
        if char == "{":
            depth += 1
        elif char == "}":
            depth -= 1
        if char == "," and depth == 0:
            parts.append(current)
            current = ""
        else:
            current += char
        position += 1
    parts.append(current)
    return parts


def _glob_expand_braces(pattern: str) -> list[str] | None:
    """Expand ``{a,b}`` the way Ruby's ``ruby_brace_expand`` does.

    Expansion runs over the raw pattern before any other rule, honours only
    ``\\`` escapes and nesting (bracket classes are not special here), and a
    ``{`` without its ``}`` makes the whole pattern match nothing (None).
    """
    index = 0
    while index < len(pattern):
        char = pattern[index]
        if char == "\\":
            index += 2
            continue
        if char == "{":
            end = _glob_brace_end(pattern, index)
            if end is None:
                return None
            prefix, suffix = pattern[:index], pattern[end + 1:]
            expanded: list[str] = []
            for alternative in _glob_split_alternatives(pattern[index + 1:end]):
                more = _glob_expand_braces(prefix + alternative + suffix)
                if more is None:
                    return None
                expanded.extend(more)
            return expanded
        index += 1
    return [pattern]


def gitlab_changes_match(pattern: str, path: str) -> bool:
    """Whether GitLab's `rules:changes` glob `pattern` matches `path`.

    A glob this translation cannot express (for example a reversed range)
    matches nothing, so the coverage check fails closed on it.
    """
    expansions = _glob_expand_braces(pattern)
    if expansions is None:
        return False
    for expansion in expansions:
        try:
            if re.fullmatch(_gitlab_glob_regex(expansion), path) is not None:
                return True
        except re.error:
            continue
    return False


def pattern_covers(pattern: str, sample: str) -> bool:
    """Whether a `changes:` glob admits the paths a tool trigger stands for.

    A tool's `triggers` name its paths (``ic/tools-src/gitlab/**``); the job
    must run when any of them changes. The trigger's ``**`` is stood in for
    by a direct file, a nested source file and a dot directory, and GitLab's
    own matching rule must admit all three.
    """
    stand_ins = ("Cargo.toml", "src/lib.rs", ".cargo/config.toml")
    samples = {sample.replace("**", stand_in) for stand_in in stand_ins}
    return all(gitlab_changes_match(pattern, path) for path in samples)


def validate_wasm_tools_check_shape(merged: dict, errors: list[str]) -> None:
    """Pin wasm-tools-check so the gate cannot degrade silently (WI#809).

    The job must be blocking, inherit the Rust bootstrap, run the plan-driven
    runner in the test stage, and its MR `changes:` globs must cover every
    production tool's declared triggers — otherwise a tool edit would skip
    the very job meant to compile it.
    """
    job = merged.get(WASM_TOOL_PLAN_JOB)
    if not isinstance(job, dict):
        errors.append(f"{WASM_TOOL_PLAN_JOB} job missing")
        return
    effective = resolve_extends(job, merged)
    if effective.get("allow_failure") is True or effective.get(EXTENDS_TRUNCATED_KEY):
        errors.append(f"{WASM_TOOL_PLAN_JOB} must be blocking")
    if not extends_template(job, ".rust-job"):
        errors.append(f"{WASM_TOOL_PLAN_JOB} must extend .rust-job for the pinned Rust bootstrap")
    if effective.get("stage") != "test":
        errors.append(f"{WASM_TOOL_PLAN_JOB} must run in the test stage")
    script = _script_text(effective.get("script"))
    if WASM_TOOL_PLAN_RUNNER not in script:
        errors.append(f"{WASM_TOOL_PLAN_JOB} must run {WASM_TOOL_PLAN_RUNNER}")
    if "wasm32-wasip2" not in script:
        errors.append(f"{WASM_TOOL_PLAN_JOB} must install the wasm32-wasip2 target")
    conditions = [
        str(rule.get("if", "")) for rule in effective.get("rules") or [] if isinstance(rule, dict)
    ]
    for required in FULL_VALIDATION_RULES[:2]:
        if required not in conditions:
            errors.append(
                f"{WASM_TOOL_PLAN_JOB} must also run for {required!r}, as every required check does"
            )
    changes: list[str] = []
    for rule in effective.get("rules") or []:
        if isinstance(rule, dict) and "merge_request_event" in str(rule.get("if", "")):
            changes.extend(glob for glob in rule.get("changes") or [] if isinstance(glob, str))
    if not changes:
        errors.append(f"{WASM_TOOL_PLAN_JOB} needs an MR rule with changes: globs")
    if not DELIVERABLES.is_file():
        return
    try:
        data = json.loads(DELIVERABLES.read_text(encoding="utf-8"))
    except json.JSONDecodeError:
        return
    for entry in data.get("deliverables", []):
        if not isinstance(entry, dict) or entry.get("status") != "production":
            continue
        if WASM_TOOL_PLAN_JOB not in (entry.get("ci") or []):
            continue
        for trigger in entry.get("triggers") or []:
            if not isinstance(trigger, str):
                continue
            if not any(pattern_covers(glob, trigger) for glob in changes):
                errors.append(
                    f"{WASM_TOOL_PLAN_JOB} changes: globs do not cover trigger "
                    f"{trigger!r} of production tool {entry.get('name')!r}"
                )


def validate_standalone_sidecars_check_shape(merged: dict, errors: list[str]) -> None:
    """Keep the standalone sidecar compile gate blocking and path-complete."""
    job = merged.get(STANDALONE_SIDECAR_PLAN_JOB)
    if not isinstance(job, dict):
        errors.append(f"{STANDALONE_SIDECAR_PLAN_JOB} job missing")
        return
    effective = resolve_extends(job, merged)
    if effective.get("allow_failure") is True or effective.get(EXTENDS_TRUNCATED_KEY):
        errors.append(f"{STANDALONE_SIDECAR_PLAN_JOB} must be blocking")
    if not extends_template(job, ".rust-job"):
        errors.append(
            f"{STANDALONE_SIDECAR_PLAN_JOB} must extend .rust-job for the pinned Rust bootstrap"
        )
    if effective.get("stage") != "test":
        errors.append(f"{STANDALONE_SIDECAR_PLAN_JOB} must run in the test stage")
    script = _script_text(effective.get("script"))
    for required in (
        STANDALONE_SIDECAR_PLAN_RUNNER,
        "libtesseract-dev",
        "libclang-dev",
        "sha256sum -c SHA256SUMS",
    ):
        if required not in script:
            errors.append(f"{STANDALONE_SIDECAR_PLAN_JOB} must run or install {required}")
    conditions = [
        str(rule.get("if", "")) for rule in effective.get("rules") or [] if isinstance(rule, dict)
    ]
    required_rules = FULL_VALIDATION_RULES[:4] + FULL_VALIDATION_RULES[-1:]
    for required in required_rules:
        if required not in conditions:
            errors.append(f"{STANDALONE_SIDECAR_PLAN_JOB} must also run for {required!r}")
    changes: list[str] = []
    for rule in effective.get("rules") or []:
        if isinstance(rule, dict) and "merge_request_event" in str(rule.get("if", "")):
            changes.extend(glob for glob in rule.get("changes") or [] if isinstance(glob, str))
    if not changes:
        errors.append(f"{STANDALONE_SIDECAR_PLAN_JOB} needs an MR rule with changes: globs")
    if not DELIVERABLES.is_file():
        return
    try:
        data = json.loads(DELIVERABLES.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return
    for entry in data.get("deliverables", []):
        if not isinstance(entry, dict) or entry.get("status") != "production":
            continue
        if STANDALONE_SIDECAR_PLAN_JOB not in (entry.get("ci") or []):
            continue
        for trigger in entry.get("triggers") or []:
            if not isinstance(trigger, str):
                continue
            if not any(pattern_covers(glob, trigger) for glob in changes):
                errors.append(
                    f"{STANDALONE_SIDECAR_PLAN_JOB} changes: globs do not cover trigger "
                    f"{trigger!r} of production sidecar {entry.get('name')!r}"
                )


def validate_deliverables_manifest(merged: dict, errors: list[str]) -> None:
    if not DELIVERABLES.is_file():
        errors.append(".gitlab/deliverables.json missing")
        return
    try:
        data = json.loads(DELIVERABLES.read_text(encoding="utf-8"))
    except json.JSONDecodeError as error:
        errors.append(f".gitlab/deliverables.json is not valid JSON: {error}")
        return
    if data.get("schema") != 1:
        errors.append(".gitlab/deliverables.json schema must be 1")
        return
    entries = data.get("deliverables")
    if not isinstance(entries, list) or not entries:
        errors.append(".gitlab/deliverables.json must contain a non-empty deliverables list")
        return

    known_jobs = {
        name
        for name, value in merged.items()
        if isinstance(value, dict) and not name.startswith(".")
    }
    seen_names: set[str] = set()
    seen_lockfiles: dict[str, str] = {}
    for entry in entries:
        name = entry.get("name", "<unnamed>")
        for key in DELIVERABLE_REQUIRED_KEYS:
            if key not in entry:
                errors.append(f"deliverable {name!r} missing key {key!r}")
        if name in seen_names:
            errors.append(f"deliverable {name!r} is declared twice")
        seen_names.add(name)
        status = entry.get("status")
        if status not in DELIVERABLE_STATUSES:
            errors.append(
                f"deliverable {name!r} has unknown status {status!r}; "
                f"expected one of {sorted(DELIVERABLE_STATUSES)}"
            )
        for key in ("manifest", "lockfile"):
            path = entry.get(key)
            safe = safe_relative_path(path)
            if safe is None:
                errors.append(f"deliverable {name!r} {key} {path!r} is not a safe repository path")
            elif not (ROOT / safe).is_file():
                errors.append(f"deliverable {name!r} {key} {path!r} does not exist")
        lockfile = entry.get("lockfile")
        if isinstance(lockfile, str):
            if lockfile in seen_lockfiles:
                errors.append(
                    f"deliverable {name!r} and {seen_lockfiles[lockfile]!r} share "
                    f"lockfile {lockfile}"
                )
            seen_lockfiles[lockfile] = name
        ci = entry.get("ci")
        if status == "production" and not ci:
            errors.append(
                f"production deliverable {name!r} must declare at least one CI job"
            )
        if isinstance(ci, list):
            for job in ci:
                if not isinstance(job, str) or not job:
                    errors.append(f"deliverable {name!r} ci entry {job!r} is not a job name")
                elif job not in known_jobs:
                    errors.append(
                        f"deliverable {name!r} references unknown CI job {job!r}"
                    )

    build_lockfiles = validate_build_inputs(data, merged, errors)
    for lockfile, name in build_lockfiles.items():
        if lockfile in seen_lockfiles:
            errors.append(f"build input {name!r} shares deliverable lockfile {lockfile}")
        seen_lockfiles[lockfile] = name
    tracked = collect_tracked_lockfiles()
    unclassified = sorted(tracked - set(seen_lockfiles))
    if unclassified:
        errors.append(
            "tracked Cargo.lock roots missing from .gitlab/deliverables.json: "
            f"{unclassified}"
        )
    vanished = sorted(set(seen_lockfiles) - tracked)
    if vanished:
        errors.append(
            f".gitlab/deliverables.json classifies lockfiles that are not tracked: {vanished}"
        )


def cross_check_image_digest(
    variables: dict[str, str],
    name: str,
    dockerfile: pathlib.Path,
    from_package: str,
    display: str,
    errors: list[str],
) -> None:
    """A CI lane image must test with the same content the worker image
    builds and runs with (MR !1552 review ER-5). Fail closed: a missing
    Dockerfile, an unpinned/malformed FROM, or no matching FROM at all must
    not silently dissolve the tie this check exists to enforce (MR !1566
    review EZ-3)."""
    match = DIGEST_PATTERN.search(variables.get(name, ""))
    if not match:
        return
    if not dockerfile.is_file():
        errors.append(
            f"{display} missing; cannot cross-check {name} against its "
            f"{from_package} FROM digest(s)"
        )
        return
    dockerfile_text = dockerfile.read_text(encoding="utf-8")
    # Tie every FROM whose repository's last path segment is the package's
    # (any registry or namespace: `docker.io/node`, a mirror path and a bare
    # `node` all count), followed by a tag/digest/whitespace boundary so a
    # `nodejs`-style name does not stand in for the pinned package (MR !1669
    # review IK-1: the previous full-repository match left `docker.io/node`
    # and mirror-path spellings untied).
    repository = re.escape(from_package.rsplit("/", 1)[-1])
    from_lines = [
        line.strip()
        for line in dockerfile_text.splitlines()
        if re.match(
            rf"^\s*(?i:FROM)\s+(?:--platform=\S+\s+)?(?:\S*/)?{repository}[:@\s]",
            line,
        )
    ]
    if not from_lines:
        errors.append(
            f"{display} has no {from_package} FROM line; cannot cross-check {name}"
        )
    dockerfile_digests = set()
    for from_line in from_lines:
        digest_match = re.search(r"@sha256:([0-9a-f]{64})(?![0-9a-fA-F])", from_line)
        if digest_match:
            dockerfile_digests.add(digest_match.group(1))
        else:
            errors.append(
                f"{display} {from_package} FROM is not pinned "
                f"to a 64-char lowercase sha256 digest: {from_line!r}"
            )
    if dockerfile_digests and dockerfile_digests != {match.group(1)}:
        errors.append(
            f"{name} digest must match the {from_package} digest(s) in {display}"
        )


def release_snapshot_floor() -> str | None:
    """Newest DEBIAN_SNAPSHOT any release tag shipped, or None without git.

    A hardcoded floor alone let a complete snapshot revert pass silently
    (WI#1062 study note): every pin could walk back to the floor and CI
    stayed green. Comparing against what the tree actually released makes a
    refresh monotonic. Tags from before the variable existed are skipped;
    the CVE floor still applies beneath this one.
    """
    try:
        result = subprocess.run(
            ["git", "tag", "--list", "v*"],
            cwd=ROOT, capture_output=True, text=True, check=False,
        )
    except (FileNotFoundError, NotADirectoryError):
        return None
    if result.returncode != 0:
        return None
    shipped = []
    for tag in (line.strip() for line in result.stdout.splitlines()):
        if not re.fullmatch(RELEASE_TAG_PREDICATE, tag):
            continue
        defaults = subprocess.run(
            ["git", "show", f"{tag}:{DEFAULTS.relative_to(ROOT).as_posix()}"],
            cwd=ROOT, capture_output=True, text=True, check=False,
        )
        if defaults.returncode != 0:
            continue
        match = re.search(
            r"(?m)^\s*CI_DEBIAN_SNAPSHOT:\s*[\"']?(\d{8}T\d{6}Z)[\"']?\s*$",
            defaults.stdout,
        )
        if match:
            shipped.append(match.group(1))
    return max(shipped) if shipped else None


def validate_worker_snapshots(variables: dict[str, str], errors: list[str]) -> None:
    """Every image that runs agent-authored commands must share one snapshot.

    The sandbox image runs tenant `shell` commands too, so it is gated with
    the workers (WI#1062); whichever pin drifts alone breaks the match.
    """
    snapshot = variables.get("CI_DEBIAN_SNAPSHOT", "")
    if not re.fullmatch(r"\d{8}T\d{6}Z", snapshot):
        errors.append("CI_DEBIAN_SNAPSHOT must be a snapshot timestamp")
        return
    minimum_snapshot = max(SNAPSHOT_CVE_FLOOR, release_snapshot_floor() or SNAPSHOT_CVE_FLOOR)
    if snapshot < minimum_snapshot:
        errors.append("CI_DEBIAN_SNAPSHOT predates the CVE-2026-109518 APT fixes")
    override = variables.get(SANDBOX_SNAPSHOT_OVERRIDE, "")
    if override and override != snapshot:
        errors.append(
            f"{SANDBOX_SNAPSHOT_OVERRIDE} must match CI_DEBIAN_SNAPSHOT; "
            "an override would detach the sandbox image from the pinned set"
        )
    for dockerfile in (
        KIMI_DOCKERFILE, PEBBLE_DOCKERFILE, OPENCODE_DOCKERFILE, OPENCODE2_DOCKERFILE,
        LUNARDEPTH_DOCKERFILE, SANDBOX_DOCKERFILE,
    ):
        if not dockerfile.is_file():
            errors.append(f"{dockerfile} missing; cannot cross-check CI_DEBIAN_SNAPSHOT")
            continue
        values = re.findall(
            r"(?m)^\s*(?i:ARG)\s+DEBIAN_SNAPSHOT=(\S+?)\s*$",
            dockerfile.read_text(encoding="utf-8"),
        )
        normalized = {value.strip("\"'") for value in values}
        if not normalized or normalized != {snapshot}:
            errors.append(
                f"{dockerfile} ARG DEBIAN_SNAPSHOT must match CI_DEBIAN_SNAPSHOT"
            )
        if any(
            not re.fullmatch(r"\d{8}T\d{6}Z", value) or value < minimum_snapshot
            for value in normalized
        ):
            errors.append(
                f"{dockerfile} ARG DEBIAN_SNAPSHOT predates the CVE-2026-109518 APT fixes"
            )


def validate_ci_tool_image_pins(merged: dict, variables: dict[str, str], errors: list[str]) -> None:
    """CI image pins, the reviewed pgvector service, and (WI#1122) the dev pins.

    The dev-surface check lives here so it runs wherever the reviewed pgvector
    image is already enforced: `main()` and every caller of this function get
    it, and it reads only the two checked-in dev files, never `merged` or
    `variables`, so callers that pass an empty config still exercise it.
    """
    trust_sensitive = (
        "CI_LINT_IMAGE",
        "CI_RUST_IMAGE",
        "CI_GITLEAKS_IMAGE",
        "CI_BUN_IMAGE",
        "CI_NODE_IMAGE",
        # WI#1083: the PostgreSQL TLS KEX lane's OpenSSL >= 3.5 image.
        "CI_PG_TLS_KEX_IMAGE",
    )
    for name in trust_sensitive:
        value = variables.get(name, "")
        if not value:
            errors.append(f"defaults.yml must declare {name}")
        elif not IMAGE_PATTERN.search(value):
            errors.append(f"{name}={value!r} is not digest-pinned")

    # The worker-opencode-ts and worker-opencode2-ts lanes must test with the
    # same bun content the worker images build and run with (MR !1552 review
    # ER-5; the opencode2 tie was added after MR !1669 review IK-2 found the
    # lane's image untied).
    cross_check_image_digest(
        variables, "CI_BUN_IMAGE", OPENCODE_DOCKERFILE, "oven/bun",
        "opencode4lunarwing/Dockerfile", errors,
    )
    cross_check_image_digest(
        variables, "CI_BUN_IMAGE", OPENCODE2_DOCKERFILE, "oven/bun",
        "opencode2.4lunarwing/Dockerfile", errors,
    )
    # The worker-kimi-ts lane must test with the same node content the kimi
    # worker image builds and runs with (MR !1590 review GB-2).
    cross_check_image_digest(
        variables, "CI_NODE_IMAGE", KIMI_DOCKERFILE, "library/node",
        "kimicode4lunarwing/Dockerfile", errors,
    )
    cross_check_image_digest(
        variables, "CI_NODE_IMAGE", LUNARDEPTH_DOCKERFILE, "library/node",
        "lunardepth4lunarwing/Dockerfile", errors,
    )

    # The worker-kimi-ts lane installs its python3 apt prerequisite inside
    # the bare node image; it must come from the same pinned Debian snapshot
    # the image builds with, not the live deb.debian.org mirror (MR !1618
    # review GV-4). Fail closed like the image ties: a missing/malformed
    # variable, a missing Dockerfile, or a missing/divergent valued
    # ARG DEBIAN_SNAPSHOT must not silently dissolve the tie. The ARG match
    # tolerates Dockerfile-instruction case and indenting and strips quotes
    # (MR !1627 review HE-3), and every snapshot.debian.org URL in the
    # Dockerfile must reference ${DEBIAN_SNAPSHOT} itself — a hardcoded
    # timestamp or a renamed variable would detach the tie from what the
    # image actually builds with. The tie must also see the variants that
    # steer the build around the ARG (MR !1644 review HN-6): every line
    # mentioning DEBIAN_SNAPSHOT must be a plain ARG declaration or carry
    # the token inside a snapshot URL (an ENV after the ARG wins over it, a
    # RUN-level shell assignment re-points the RUN's URLs, a multi-name ARG
    # hides from the valued-ARG match, and shell substitution is not a
    # literal reference), and every apt `deb` source line must use HTTPS at
    # snapshot.debian.org, so a builder moved back to the live mirror or plain
    # HTTP is caught too. The host match is case-insensitive in both rules.
    snapshot = variables.get("CI_DEBIAN_SNAPSHOT", "")
    if not re.fullmatch(r"\d{8}T\d{6}Z", snapshot):
        errors.append(
            "defaults.yml CI_DEBIAN_SNAPSHOT must be a snapshot timestamp "
            f"(YYYYMMDDTHHMMSSZ), got {snapshot!r}"
        )
    elif not KIMI_DOCKERFILE.is_file():
        errors.append(
            "kimicode4lunarwing/Dockerfile missing; cannot cross-check "
            "CI_DEBIAN_SNAPSHOT against its ARG DEBIAN_SNAPSHOT"
        )
    else:
        dockerfile_text = KIMI_DOCKERFILE.read_text(encoding="utf-8")
        snapshot_args = [
            match.strip("\"'")
            for match in re.findall(
                r"(?m)^\s*(?i:ARG)\s+DEBIAN_SNAPSHOT=(\S+?)\s*$", dockerfile_text
            )
        ]
        if not snapshot_args:
            errors.append(
                "kimicode4lunarwing/Dockerfile has no valued ARG DEBIAN_SNAPSHOT; "
                "cannot cross-check CI_DEBIAN_SNAPSHOT"
            )
        elif set(snapshot_args) != {snapshot}:
            errors.append(
                "CI_DEBIAN_SNAPSHOT must match the ARG DEBIAN_SNAPSHOT value(s) in "
                "kimicode4lunarwing/Dockerfile"
            )
        hardcoded_snapshots = [
            stamp
            for stamp in re.findall(
                r"(?i:snapshot\.debian\.org)/archive/[^/\s\"']+/([^/\s\"']+)/",
                dockerfile_text,
            )
            if stamp != "${DEBIAN_SNAPSHOT}"
        ]
        if hardcoded_snapshots:
            errors.append(
                "kimicode4lunarwing/Dockerfile snapshot.debian.org URLs must use "
                "${DEBIAN_SNAPSHOT}, not a hardcoded or renamed value: "
                f"{hardcoded_snapshots}"
            )
        # MR !1644 review HN-6: every DEBIAN_SNAPSHOT mention must be a
        # plain ARG declaration or a literal ${DEBIAN_SNAPSHOT} inside a
        # snapshot URL; every apt deb source must be a snapshot URL.
        snapshot_arg_line = re.compile(r"^\s*(?i:ARG)\s+DEBIAN_SNAPSHOT(?:=\S+)?\s*$")
        snapshot_url_reference = re.compile(
            r"(?i:snapshot\.debian\.org)/archive/[^/\s\"']+/\$\{DEBIAN_SNAPSHOT\}(?:[/\s]|$)"
        )
        stray_references = [
            line.strip()
            for line in dockerfile_text.splitlines()
            if "DEBIAN_SNAPSHOT" in line
            and not snapshot_arg_line.match(line)
            and not snapshot_url_reference.search(line)
        ]
        if stray_references:
            errors.append(
                "kimicode4lunarwing/Dockerfile DEBIAN_SNAPSHOT references must be "
                "ARG declarations or ${DEBIAN_SNAPSHOT} snapshot URLs: "
                f"{stray_references}"
            )
        # Run-135 IP-2 (MR !1680 review; after MR !1665 review IF-3): every
        # apt source on a line must be a snapshot source, not just one of
        # them (a line-level check let one RUN line add a live mirror beside
        # a snapshot one). Any URL scheme counts (apt's mirror+http,
        # tor+https, file:), the type and field names are matched
        # case-insensitively, a literal printf newline or tab separates
        # tokens, and every URI of a deb822 URIs: field is checked.
        bs = chr(92)
        quotes = chr(34) + chr(39)
        sep = f"(?:{bs}s|{bs}{bs}t)+"
        boundary = f"(?:^|[{quotes}{bs}s]|{bs}{bs}[nt])"
        one_line_source = re.compile(
            f"{boundary}deb(?:-src)?{sep}(?:{bs}[[^{bs}]]*{bs}]{sep})?"
            f"([a-z][a-z0-9+.-]*:{bs}S*)",
            re.IGNORECASE,
        )
        deb822_uris = re.compile(f"{boundary}URIs:([^{quotes}]*)", re.IGNORECASE)
        snapshot_uri = re.compile(
            f"https://snapshot{bs}.debian{bs}.org/archive/", re.IGNORECASE
        )

        def live_sources(line: str) -> list[str]:
            uris = [found.group(1) for found in one_line_source.finditer(line)]
            for found in deb822_uris.finditer(line):
                value = found.group(1).split(bs + "n")[0].replace(bs + "t", " ")
                uris.extend(value.split() or [""])
            return [uri for uri in uris if not snapshot_uri.match(uri)]

        non_snapshot_sources = [
            line.strip() for line in dockerfile_text.splitlines() if live_sources(line)
        ]
        if non_snapshot_sources:
            errors.append(
                "kimicode4lunarwing/Dockerfile apt deb sources must use HTTPS "
                f"snapshot.debian.org: {non_snapshot_sources}"
            )

    literal_images = {
        ".worker-candidate": "docker.io/moby/buildkit:v0.34.1-rootless@sha256:f68752a5a94acfcdad2d07867b7075601a421638e17fc5f28efc1c814d0c4f89",
        ".worker-scan": "docker.io/aquasec/trivy:0.76.1@sha256:790fd66d1697395d8693d1acaa1ea702406a20f109b6fc7bac8db623eca6c06c",
        ".worker-promotion": "docker.io/library/python:3.12-slim-bookworm@sha256:d50fb7611f86d04a3b0471b46d7557818d88983fc3136726336b2a4c657aa30b",
    }
    for template_name, expected in literal_images.items():
        image = image_name(merged.get(template_name, {}).get("image"))
        if image != expected:
            errors.append(
                f"{template_name} image {image!r} differs from the reviewed pin {expected!r}"
            )

    pg_integration = merged.get("rust-test-postgres-integration", {})
    pg_integration_image = image_name(pg_integration.get("image"))
    if (
        pg_integration.get("script")
        and pg_integration_image != "$CI_PG_TLS_KEX_IMAGE"
    ):
        errors.append(
            "rust-test-postgres-integration must use CI_PG_TLS_KEX_IMAGE so its "
            "local TLS KEX server has the reviewed Rust/OpenSSL toolchain"
        )

    expected_pg_kex_image = (
        f"docker.io/library/rust:{EXPECTED_RUST_VERSION}-trixie@sha256:"
    )
    if not variables.get("CI_PG_TLS_KEX_IMAGE", "").startswith(expected_pg_kex_image):
        errors.append(
            "CI_PG_TLS_KEX_IMAGE must use "
            f"rust:{EXPECTED_RUST_VERSION}-trixie for PostgreSQL 18/OpenSSL 3.5+"
        )

    pg_service = merged.get("rust-test-postgres-integration", {}).get("services", [])
    if not any(
        isinstance(service, dict) and service.get("name") == REVIEWED_PG_IMAGE
        for service in pg_service
    ):
        errors.append(
            "rust-test-postgres-integration must use the reviewed tenant pgvector "
            f"service {REVIEWED_PG_IMAGE!r}"
        )
    if not MT_ADMIN_SCRIPT.is_file():
        errors.append("ic/scripts/lunarwing-mt-admin.sh missing; cannot verify PG_IMAGE")
    else:
        match = re.search(
            r'(?m)^PG_IMAGE="\$\{LUNARWING_MT_PG_IMAGE:-([^}]+)\}"$',
            MT_ADMIN_SCRIPT.read_text(encoding="utf-8"),
        )
        if match is None:
            errors.append("mt-admin PG_IMAGE default is missing or not a single image reference")
        elif match.group(1) != REVIEWED_PG_IMAGE:
            errors.append(
                f"mt-admin PG_IMAGE {match.group(1)!r} differs from the CI/reviewed "
                f"pgvector image {REVIEWED_PG_IMAGE!r}"
            )
    validate_dev_pg_image_pins(errors)


# WI#1126: the dev pgvector gate has to read the effective configuration, not
# the first text match. YAML anchors and `<<:` merge keys resolve to the image
# `docker compose up` would actually pull, and a shell harness has no such
# resolution at all — a value assigned inside a function body overrides the
# top-level default once that function runs, so every assignment is read.
DEV_PG_ASSIGNMENT_PATTERN = re.compile(
    r'(?m)^[ \t]*PG_IMAGE=(?P<value>"(?:[^"\\]|\\.)*"|\'[^\']*\'|[^\s#;]+)'
)
DEV_PG_IMAGE_TOKEN_PATTERN = re.compile(r"(?i)pgvector(?:[/:@]|$)")
# `docker run -d pgvector/pgvector:pg16` is the revert this gate exists to
# catch, in any spelling: bare, registry-prefixed, or a `${VAR:-...}` default
# expansion. The boundaries keep it to that token — it is not matched inside a
# longer name, and a digest pin (`...:pg16@sha256:...`) is not matched at all.
DEV_PG_BARE_TAG_PATTERN = re.compile(
    r"(?i)(?<![\w./])(?:[\w.-]+(?:[.:][\w.-]+)*/)?pgvector/pgvector:pg16(?![\w.:@/-])"
)
# Shell comments are blanked before the token scan so that a comment naming the
# tag does not fail CI. Quote tracking is out of scope: a `#` inside a quoted
# string blanks the rest of that line, which can hide a tag after it.
DEV_PG_COMMENT_PATTERN = re.compile(r"(?m)(?:^|\s)#.*$")
DEV_PG_OVERRIDE_DEFAULT_PATTERN = re.compile(r"^\$\{([A-Za-z_][A-Za-z0-9_]*):-(?P<default>.*)\}$", re.S)
DEV_PG_HARNESS_OVERRIDE = "LUNARWING_TEST_PG_IMAGE"


def dev_pg_image_uses_reviewed_digest(image: str) -> bool:
    """Whether an image reference pins the reviewed build by digest.

    The digest alone identifies the reviewed build, so any registry prefix and
    any tag (or none) in front of it is accepted; a tag-only reference is not.
    The comparison is case-insensitive because a digest is a content address —
    no spelling of it can resolve to a floating tag.
    """
    digest = image.partition("@")[2].partition(":")[2]
    return digest.lower() == REVIEWED_PG_DIGEST


def load_dev_compose_services(path: pathlib.Path) -> dict:
    """Parse a compose file into its `services` mapping, or raise ValueError.

    Duplicate keys resolve the way PyYAML resolves them — last one wins — which
    is also what compose itself does, so the returned mapping *is* the effective
    configuration.
    """
    try:
        document = yaml.safe_load(path.read_text(encoding="utf-8"))
    except yaml.YAMLError as error:
        detail = getattr(error, "problem", None) or str(error).splitlines()[0]
        raise ValueError(f"cannot parse YAML: {detail}") from None
    if not isinstance(document, dict):
        raise ValueError("must contain a YAML mapping")
    services = document.get("services")
    if not isinstance(services, dict):
        raise ValueError("has no `services` mapping")
    return services


def dev_pg_default_image(image: str) -> str:
    """The image a compose or harness value resolves to with no operator override.

    `${VAR:-default}` resolves to `default` when the variable is unset, which is
    the default this gate exists to pin; a plain reference resolves to itself.
    """
    match = DEV_PG_OVERRIDE_DEFAULT_PATTERN.match(image)
    return match.group("default") if match else image


def collect_dev_pg_assignments(text: str) -> list[str]:
    """Every `PG_IMAGE=` value in a shell harness, in file order."""
    values = []
    for match in DEV_PG_ASSIGNMENT_PATTERN.finditer(text):
        value = match.group("value")
        if len(value) >= 2 and value[0] == value[-1] and value[0] in "\"'":
            value = value[1:-1]
        values.append(value)
    return values


def dev_pg_harness_bare_tags(text: str) -> list[str]:
    """Floating pgvector tags used outside a `PG_IMAGE` assignment.

    Each `PG_IMAGE=` value is masked out of the code it is checked as, so the
    pinned default is never scanned, and comments are blanked so that prose
    naming the tag does not fail CI.
    """
    spans = [match.span("value") for match in DEV_PG_ASSIGNMENT_PATTERN.finditer(text)]
    code = []
    position = 0
    for start, end in spans:
        code.append(text[position:start])
        position = end
    code.append(text[position:])
    scanned = DEV_PG_COMMENT_PATTERN.sub(
        lambda match: " " * len(match.group(0)), "".join(code)
    )
    return sorted({match.group(0) for match in DEV_PG_BARE_TAG_PATTERN.finditer(scanned)})


def check_dev_compose_pg_image(errors: list[str]) -> None:
    """WI#1122/WI#1126: every pgvector image in the dev compose must be pinned.

    The `postgres` service must exist, must default to the reviewed digest and
    must keep the operator override, and so must every other service pulling a
    pgvector image — a floating sibling is the same drift.
    """
    if not DEV_COMPOSE.is_file():
        errors.append("ic/docker-compose.yml missing; cannot verify the dev PostgreSQL image")
        return
    try:
        services = load_dev_compose_services(DEV_COMPOSE)
    except ValueError as error:
        errors.append(f"ic/docker-compose.yml {error}; cannot verify the dev PostgreSQL image")
        return
    if "postgres" not in services:
        errors.append(
            "ic/docker-compose.yml has no `postgres` service; cannot verify the "
            "dev PostgreSQL image"
        )
        return
    for name, service in services.items():
        image = image_name(service.get("image")) if isinstance(service, dict) else None
        if image is None:
            if name == "postgres":
                errors.append("ic/docker-compose.yml has no literal postgres image: line")
            continue
        is_postgres = name == "postgres"
        default = dev_pg_default_image(image)
        if not is_postgres and not DEV_PG_IMAGE_TOKEN_PATTERN.search(default):
            continue
        if not dev_pg_image_uses_reviewed_digest(default):
            subject = "postgres image" if is_postgres else f"service {name!r} image"
            errors.append(
                f"ic/docker-compose.yml {subject} {image!r} does not "
                f"default to the reviewed pgvector image {REVIEWED_PG_IMAGE!r}"
            )
        elif is_postgres and image != DEV_PG_IMAGE_DEFAULT:
            errors.append(
                f"ic/docker-compose.yml postgres image {image!r} must keep the "
                f"LUNARWING_DEV_PG_IMAGE override, defaulting to {REVIEWED_PG_IMAGE!r}"
            )


def check_dev_pg_harness(errors: list[str]) -> None:
    """WI#1122/WI#1126: every PostgreSQL image the XMPP harness can use is pinned.

    The script has no YAML-style resolution: an assignment inside a function body
    wins over the top-level default once that function runs, so every assignment
    is checked, not only the first one.
    """
    if not XMPP_TEST_ENV.is_file():
        errors.append(
            "ic/scripts/lunarwing-xmpp-test-env.sh missing; cannot verify the "
            "harness PostgreSQL image"
        )
        return
    text = XMPP_TEST_ENV.read_text(encoding="utf-8")
    assignments = collect_dev_pg_assignments(text)
    if not assignments:
        errors.append(
            "ic/scripts/lunarwing-xmpp-test-env.sh has no PG_IMAGE default "
            "resolved from LUNARWING_TEST_PG_IMAGE"
        )
        return
    for image in assignments:
        if not dev_pg_image_uses_reviewed_digest(dev_pg_default_image(image)):
            errors.append(
                f"XMPP test env PG_IMAGE {image!r} differs from the "
                f"CI/reviewed pgvector image {REVIEWED_PG_IMAGE!r}"
            )
    if not any(image.startswith("${" + DEV_PG_HARNESS_OVERRIDE + ":-") for image in assignments):
        errors.append(
            "ic/scripts/lunarwing-xmpp-test-env.sh has no PG_IMAGE default "
            "resolved from LUNARWING_TEST_PG_IMAGE"
        )
    for tag in dev_pg_harness_bare_tags(text):
        errors.append(
            f"ic/scripts/lunarwing-xmpp-test-env.sh passes a bare {tag} to docker "
            'run; use "$PG_IMAGE" so the harness image stays pinned'
        )


def validate_dev_pg_image_pins(errors: list[str]) -> None:
    """WI#1122: the dev-only PostgreSQL surfaces must default to the reviewed pin.

    `ic/docker-compose.yml` and the XMPP test env used the floating
    `pgvector/pgvector:pg16` tag, which was repointed on 2026-12-08 to pgvector
    1.0.0 on Debian trixie while the tenant/CI digest stayed at 0.8.7 on
    bookworm. A dev database built from the tag is therefore no longer evidence
    about production, in either direction, and nothing in-repo recorded it.

    Both surfaces still allow an operator override, so this checks the *default*
    each one resolves to and rejects a tag-only default outright: a floating tag
    silently crosses extension majors and Debian releases again.

    WI#1126: the check reads the effective configuration — the parsed `postgres`
    service and every pgvector sibling, every `PG_IMAGE` assignment — instead of
    the first `image:` line and the first `PG_IMAGE=` line in the file.
    """
    check_dev_compose_pg_image(errors)
    check_dev_pg_harness(errors)


def validate_stage_consistency(root: dict, errors: list[str]) -> None:
    """Root `stages` must be a superset of every job/template `stage:` so a
    job pointing at a stage GitLab does not know about is rejected here, at
    validation time, instead of failing the whole pipeline after push."""
    stages = root.get("stages")
    if not isinstance(stages, list) or not stages:
        errors.append(".gitlab-ci.yml must declare a non-empty stages list")
        return

    if tuple(stages) != EXPECTED_STAGES:
        errors.append(f"root stages differ from expected order/names: {stages}")

    unknown_stages = set()
    for include in EXPECTED_INCLUDES:
        path = ROOT / include.lstrip("/")
        if not path.is_file():
            continue
        config = load_yaml(path)
        for name, entry in config.items():
            if not isinstance(entry, dict):
                continue
            stage = entry.get("stage")
            if not isinstance(stage, str):
                continue
            if stage not in stages:
                unknown_stages.add(f"{path.relative_to(ROOT)}:{name} -> {stage}")
            elif stage.startswith("."):
                errors.append(
                    f"{path.relative_to(ROOT)}:{name} declares dotted stage {stage!r}"
                )

    if unknown_stages:
        errors.append(
            "jobs reference stages missing from the root stages list: "
            + ", ".join(sorted(unknown_stages))
        )


def validate_include_shape(root: dict, loaded_configs: list, errors: list[str]) -> None:
    """Only plain local root includes, and no nested includes.

    MR !1658 review IA-4/IA-7: GitLab merges includes declared inside an
    included file (local, remote, template, project) and honours
    `include:rules` on a root entry, but this validator reads exactly the
    seven root entries. A nested `{remote: <url>}` in a later include would
    replace a pinned lane script with content that is not even in the
    repository, and a conditional root include would drop both lanes (and
    ci-config itself) from the pipelines its rule excludes. Refuse both
    shapes outright.
    """
    for item in root.get("include", []):
        if not isinstance(item, dict) or set(item) != {"local"}:
            errors.append(f"root include entries must be plain local includes: {item!r}")
    for path, config in loaded_configs[1:]:
        if isinstance(config, dict) and "include" in config:
            errors.append(
                f"{path.relative_to(ROOT)} must not include further files; nested "
                "includes are merged by GitLab but invisible to this validator"
            )


def cargo_dependency_tables(manifest: dict) -> list[tuple[str, str, dict]]:
    """Return (kind, display name, table) for every Cargo dependency scope."""
    kinds = ("dependencies", "build-dependencies", "dev-dependencies")
    tables = []
    for kind in kinds:
        table = manifest.get(kind)
        if isinstance(table, dict):
            tables.append((kind, kind, table))

    workspace = manifest.get("workspace")
    if isinstance(workspace, dict) and isinstance(workspace.get("dependencies"), dict):
        tables.append(("workspace.dependencies", "workspace.dependencies", workspace["dependencies"]))

    targets = manifest.get("target")
    if isinstance(targets, dict):
        for target, target_config in targets.items():
            if not isinstance(target_config, dict):
                continue
            for kind in kinds:
                table = target_config.get(kind)
                if isinstance(table, dict):
                    tables.append((kind, f"target.{target}.{kind}", table))
    return tables


def safety_dependency_names(tables: list[tuple[str, str, dict]]) -> set[str]:
    names = set()
    for _kind, _label, table in tables:
        for name, spec in table.items():
            if name == "lunarwing_safety" or (
                isinstance(spec, dict) and spec.get("package") == "lunarwing_safety"
            ):
                names.add(name)
    return names


def validate_scrubber_feature_definition(label: str, manifest: dict, errors: list[str]) -> None:
    """Keep the guarded feature explicit and impossible to imply locally."""
    features = manifest.get("features", {})
    if not isinstance(features, dict) or not isinstance(features.get("test-support"), list):
        errors.append(f"{label} must declare lunarwing_safety/test-support (WI#662)")
        return
    for name, activations in features.items():
        if name != "test-support" and isinstance(activations, list) and "test-support" in activations:
            errors.append(
                f"{label} [features] {name} enables lunarwing_safety/test-support "
                "through an implied feature (WI#662)"
            )


def validate_scrubber_resolver(manifest: dict, errors: list[str]) -> None:
    """Require a resolver that separates dev features from production edges."""
    workspace = manifest.get("workspace", {})
    package = manifest.get("package", {})
    edition = package.get("edition", "2015")
    if isinstance(edition, dict) and edition.get("workspace"):
        edition = workspace.get("package", {}).get("edition", "2015")
    resolver = workspace.get("resolver", package.get("resolver"))
    if resolver is None:
        resolver = {"2021": "2", "2024": "3"}.get(edition, "1")
    if resolver not in {"2", "3"}:
        errors.append(
            "ic/Cargo.toml must use resolver 2 or 3 to isolate dev-dependency "
            "features for lunarwing_safety/test-support (WI#662)"
        )


def validate_log_scrubber_test_support(errors: list[str]) -> None:
    """WI#662: keep the scrubber's removal API out of production Cargo graphs.

    The ci-config image has neither Cargo nor git, so inspect every first-party
    manifest directly. Target-specific and renamed dependencies count, as do
    feature-table activations such as `lunarwing_safety/test-support`. The
    safety crate must declare that feature without any other local feature
    implying it, and the workspace resolver must isolate dev features.
    """
    workspace_root = WORKSPACE_MANIFEST.parent
    if not WORKSPACE_MANIFEST.is_file():
        errors.append("ic/Cargo.toml missing; cannot enforce lunarwing_safety test-support boundary")
        return

    loaded = []
    for path in sorted(workspace_root.rglob("Cargo.toml")):
        relative_parts = path.relative_to(workspace_root).parts
        if any(part in {"target", "vendor"} for part in relative_parts[:-1]):
            continue
        try:
            label = str(path.relative_to(ROOT))
        except ValueError:
            label = str(path)
        try:
            with path.open("rb") as stream:
                manifest = tomllib.load(stream)
        except (OSError, tomllib.TOMLDecodeError) as error:
            errors.append(f"cannot inspect {label} for lunarwing_safety test-support: {error}")
            continue
        tables = cargo_dependency_tables(manifest)
        loaded.append((label, manifest, tables))
        if path == WORKSPACE_MANIFEST:
            validate_scrubber_resolver(manifest, errors)

    safety_manifests = [
        (label, manifest) for label, manifest, _tables in loaded
        if manifest.get("package", {}).get("name") == "lunarwing_safety"
    ]
    if not safety_manifests:
        errors.append("missing lunarwing_safety package; cannot enforce test-support boundary (WI#662)")
    for label, manifest in safety_manifests:
        validate_scrubber_feature_definition(label, manifest, errors)

    workspace_names = set()
    for _label, _manifest, tables in loaded:
        workspace_tables = [entry for entry in tables if entry[0] == "workspace.dependencies"]
        workspace_names.update(safety_dependency_names(workspace_tables))

    for label, manifest, tables in loaded:
        safety_names = safety_dependency_names(tables) | workspace_names
        for kind, section, table in tables:
            if kind == "dev-dependencies":
                continue
            for name in sorted(safety_names.intersection(table)):
                spec = table[name]
                features = spec.get("features", []) if isinstance(spec, dict) else []
                if isinstance(features, list) and "test-support" in features:
                    errors.append(
                        f"{label} [{section}] {name} enables lunarwing_safety/test-support "
                        "outside dev-dependencies (WI#662)"
                    )

        features = manifest.get("features")
        if not isinstance(features, dict):
            continue
        for feature_name, activations in features.items():
            if not isinstance(activations, list):
                continue
            for activation in activations:
                if not isinstance(activation, str):
                    continue
                dependency, separator, activated_feature = activation.partition("/")
                if (
                    separator
                    and activated_feature == "test-support"
                    and dependency.removesuffix("?") in safety_names
                ):
                    errors.append(
                        f"{label} [features] {feature_name} enables "
                        f"lunarwing_safety/test-support via {activation!r} (WI#662)"
                    )


# WI#791: artifacts were 99.3% of project storage because no job had a
# retention short enough to matter and the project kept the latest successful
# job's artifacts forever. Expiry is per job (GitLab has no per-path expiry), so
# the validator enforces the decisions each job must state for itself:
#   * every artifacts block has an explicit, bounded expire_in;
#   * rootfs tars (hundreds of MiB, consumed only by later jobs in the same
#     pipeline) expire within two days;
#   * scan/release evidence (SBOM, vulnerability report, promotion evidence) is
#     kept at least 30 days, the longest a pipeline lives: the project deletes
#     pipelines after 30 days, and their jobs, logs and artifacts go with them
#     whatever expire_in says.
# A top-level `default: artifacts: expire_in` is required as a backstop, but
# GitLab applies `default:` only to a job that does not define the keyword, so
# it does not reach a job with its own `artifacts:` block and no expire_in; the
# backstop is not accepted in place of a job-level value.
ARTIFACT_EXPIRY_UNITS = {
    "second": 1,
    "minute": 60,
    "hour": 3600,
    "day": 86400,
    "week": 604800,
    "month": 2592000,
    "year": 31536000,
}
ARTIFACT_EXPIRY_TOKEN = re.compile(
    r"\s*(\d+)\s*(second|minute|hour|day|week|month|year)s?"
)
ARTIFACT_MAX_EXPIRY_SECONDS = 365 * 86400
ROOTFS_ARTIFACT_MAX_SECONDS = 2 * 86400
EVIDENCE_ARTIFACT_MIN_SECONDS = 30 * 86400
EVIDENCE_ARTIFACT_NAMES = (
    "worker-image-evidence.json",
    "worker-sbom.cdx.json",
    "worker-vulnerabilities.json",
)
# Top-level keys GitLab reserves; everything else mapping to a dict is a job or
# a hidden job template. `image`, `services`, `cache`, `before_script` and
# `after_script` are GitLab's deprecated global keywords and may still appear at
# the top level; `artifacts`, `retry`, `timeout`, `interruptible` and `tags` are
# not valid top-level keywords at all. All are listed so they cannot be mistaken
# for jobs.
RESERVED_TOP_LEVEL_KEYS = {
    "default", "include", "stages", "variables", "workflow",
    "image", "services", "cache", "before_script", "after_script",
    "artifacts", "retry", "timeout", "interruptible", "tags",
}


def artifact_expiry_seconds(value: object) -> int | None:
    """Seconds for a GitLab human duration, or None for unsupported values.

    `never` and unrecognised text return None so the caller fails closed: an
    artifact with no bounded expiry is exactly the WI#791 regression. GitLab
    accepts compound durations ("1 hour 30 minutes"), so the whole string must
    be consumed by `<amount> <unit>` tokens; any leftover text is unsupported.
    """
    if not isinstance(value, str):
        return None
    text = value.strip().lower()
    if not text:
        return None
    position = 0
    total = 0
    for match in ARTIFACT_EXPIRY_TOKEN.finditer(text):
        if match.start() != position:
            return None
        total += int(match.group(1)) * ARTIFACT_EXPIRY_UNITS[match.group(2)]
        position = match.end()
    if position != len(text) or total <= 0:
        return None
    return total


def validate_artifact_retention(merged: dict, errors: list[str]) -> None:
    """WI#791: every artifact has an explicit, bounded, deliberate expiry."""
    default_section = merged.get("default")
    default_artifacts = (
        default_section.get("artifacts") if isinstance(default_section, dict) else None
    )
    if not isinstance(default_artifacts, dict) or "expire_in" not in default_artifacts:
        errors.append(
            "defaults.yml default:artifacts must set expire_in as a retention "
            "backstop (WI#791)"
        )
    else:
        backstop = artifact_expiry_seconds(default_artifacts["expire_in"])
        if backstop is None:
            errors.append(
                "defaults.yml default:artifacts expire_in "
                f"{default_artifacts['expire_in']!r} is not a bounded duration (WI#791)"
            )
    # A top-level `artifacts:` is not a GitLab keyword (the deprecated global
    # keywords are image, services, cache, before_script and after_script), so
    # this cannot arise in a valid config. Bound it defensively anyway: config
    # that writes one gets a bounded value rather than an implicit default.
    global_artifacts = merged.get("artifacts")
    if isinstance(global_artifacts, dict) and artifact_expiry_seconds(
        global_artifacts.get("expire_in")
    ) is None:
        errors.append(
            "top-level artifacts expire_in "
            f"{global_artifacts.get('expire_in')!r} is not a bounded duration (WI#791)"
        )

    for name, job in merged.items():
        if name in RESERVED_TOP_LEVEL_KEYS or not isinstance(job, dict):
            continue
        effective = resolve_extends(job, merged)
        if effective.get(EXTENDS_TRUNCATED_KEY):
            # A cyclic or over-deep extends chain hides whatever the chain would
            # have contributed, including an artifacts block or its expire_in.
            # Refuse rather than certify only the keys visible at truncation.
            errors.append(
                f"{name} has an extends chain deeper than the budget; its "
                "artifact retention cannot be verified (WI#791)"
            )
            continue
        artifacts = effective.get("artifacts")
        if not isinstance(artifacts, dict):
            continue
        expire_in = artifacts.get("expire_in")
        seconds = artifact_expiry_seconds(expire_in)
        if seconds is None:
            errors.append(
                f"{name} declares artifacts but its expire_in {expire_in!r} is "
                "missing or not a bounded duration (WI#791)"
            )
            continue
        if seconds > ARTIFACT_MAX_EXPIRY_SECONDS:
            errors.append(
                f"{name} keeps artifacts for {expire_in!r}; one year is the "
                "longest reviewed retention (WI#791)"
            )
        paths = artifacts.get("paths", [])
        if isinstance(paths, str):
            paths = [paths]
        paths = [str(path) for path in paths] if isinstance(paths, list) else []
        if any("rootfs" in path for path in paths) and seconds > ROOTFS_ARTIFACT_MAX_SECONDS:
            errors.append(
                f"{name} uploads a rootfs tar with expire_in {expire_in!r}; "
                "rootfs tars are pipeline-scoped and must expire within 2 days (WI#791)"
            )
        if any(
            path.endswith(evidence) for path in paths for evidence in EVIDENCE_ARTIFACT_NAMES
        ) and seconds < EVIDENCE_ARTIFACT_MIN_SECONDS:
            errors.append(
                f"{name} keeps scan/release evidence for {expire_in!r}; evidence "
                "must be held at least 30 days, the most a pipeline outlives "
                "(WI#791)"
            )


def main() -> int:
    errors: list[str] = []
    validate_log_scrubber_test_support(errors)
    root = load_yaml(ROOT_CONFIG)
    validate_stage_consistency(root, errors)
    includes = [item.get("local") for item in root.get("include", [])]
    if includes != EXPECTED_INCLUDES:
        errors.append(f"root includes differ from expected order: {includes}")

    configs = [ROOT_CONFIG]
    for include in EXPECTED_INCLUDES:
        path = ROOT / include.lstrip("/")
        if not path.is_file():
            errors.append(f"missing local include: {include}")
        else:
            configs.append(path)

    loaded_configs = [(path, load_yaml(path)) for path in configs]
    validate_include_shape(root, loaded_configs, errors)
    merged_variables = collect_variables(loaded_configs)
    # GitLab deep-merges the includes in order and then merges the root
    # file over them — the root always wins. The previous root-first
    # shallow update() let a root-file entry for a pinned job override the
    # include's definition while the validators below kept checking the
    # include's block (MR !1647 review HP-2). On the real tree no top-level
    # key is defined in two files, so this reorder leaves the merged view
    # identical.
    merged_config: dict = {}
    for _path, config in loaded_configs[1:]:
        merged_config = merge_ci_hashes(merged_config, config)
    merged_config = merge_ci_hashes(merged_config, loaded_configs[0][1])
    # The workflow is read from the merged view: a root-file `workflow:`
    # replaces the include's rules array in GitLab (MR !1658 review IA-1).
    workflow = dict(merged_config.get("workflow", {}))
    workflow_rules = workflow.get("rules", [])
    conditions = "\n".join(str(rule.get("if", "")) for rule in workflow_rules)
    if "merge_request_event" not in conditions or "CI_OPEN_MERGE_REQUESTS" not in conditions:
        errors.append("workflow must enable MR pipelines and suppress duplicate branch pipelines")

    for path, config in loaded_configs:
        for name, value in config.items():
            if not isinstance(value, dict):
                continue
            image = image_name(value.get("image"))
            if image:
                resolved_image = resolve_variables(image, merged_variables)
                if not IMAGE_PATTERN.search(resolved_image):
                    errors.append(
                        f"{path.relative_to(ROOT)}:{name} uses unpinned image "
                        f"{image} (resolved: {resolved_image})"
                    )

            rules = value.get("rules", [])
            if isinstance(rules, list):
                for index, rule in enumerate(rules, start=1):
                    if (
                        isinstance(rule, dict)
                        and rule.get("when") == "manual"
                        and "allow_failure" not in rule
                    ):
                        errors.append(
                            f"{path.relative_to(ROOT)}:{name} manual rule {index} must "
                            "explicitly set allow_failure"
                        )

            script = value.get("script", [])
            if isinstance(script, str):
                script = [script]
            for command in script:
                if isinstance(command, str) and DIRECT_CARGO_PATTERN.search(command):
                    errors.append(
                        f"{path.relative_to(ROOT)}:{name} bypasses .gitlab/scripts/cargo-ci.sh"
                    )

    for script in (ROOT / ".gitlab" / "scripts").iterdir():
        if script.suffix in {".sh", ".py"} and not script.is_file():
            errors.append(f"invalid CI helper: {script.relative_to(ROOT)}")

    defaults_path = ROOT / ".gitlab" / "ci" / "defaults.yml"
    defaults = load_yaml(defaults_path)
    validate_cargo_profiles(defaults, errors)
    validate_release_gates(merged_config, defaults, errors)
    validate_worker_publication(merged_config, errors)
    validate_test_shapes(merged_config, errors)
    validate_cavepony_version(merged_config, errors)
    validate_cargo_deny_gate(merged_config, errors)
    validate_satellite_advisory_sweep(merged_config, errors)
    validate_advisory_gates_not_optional(merged_config, errors)
    validate_deny_toml_advisories(errors)
    validate_worker_ts_lanes(merged_config, errors)
    validate_pebble_rust_lane(merged_config, errors)
    validate_xmpp_bridge_rust_lane(merged_config, errors)
    validate_cache_trust(merged_config, errors)
    validate_artifact_retention(merged_config, errors)
    validate_worker_versions(errors)
    validate_lunardepth_versions(errors)
    validate_proxy_tool_set_sync(errors)
    validate_worker_input_manifest(errors)
    validate_trivy_ignore(errors)
    validate_trivy_gate_inputs(merged_config, errors)
    validate_deliverables_manifest(merged_config, errors)
    validate_tool_compile_coverage(merged_config, errors)
    validate_standalone_compile_coverage(merged_config, errors)
    validate_wasm_tools_check_shape(merged_config, errors)
    validate_standalone_sidecars_check_shape(merged_config, errors)
    validate_ci_tool_image_pins(merged_config, merged_variables, errors)
    validate_worker_snapshots(merged_variables, errors)
    rust_image = extract_rust_image(defaults, ".rust-job", merged_variables)
    msrv_image = extract_rust_image(defaults, ".rust-msrv-job", merged_variables)
    if rust_image is None:
        errors.append("could not extract Rust image tag/digest from defaults.yml .rust-job")
    if msrv_image is None:
        errors.append("could not extract Rust image tag/digest from defaults.yml .rust-msrv-job")
    if WORKSPACE_MANIFEST.is_file():
        with WORKSPACE_MANIFEST.open("rb") as stream:
            workspace_manifest = tomllib.load(stream)
        rust_version = workspace_manifest.get("package", {}).get("rust-version")
        if rust_version != EXPECTED_RUST_VERSION:
            errors.append(
                f"ic/Cargo.toml rust-version {rust_version!r} != expected "
                f"{EXPECTED_RUST_VERSION!r}"
            )
    else:
        errors.append("ic/Cargo.toml missing")

    if OPENCODE_DOCKERFILE.is_file():
        dockerfile_text = OPENCODE_DOCKERFILE.read_text(encoding="utf-8")
        toolchain_match = re.search(r"--default-toolchain\s+([^\s\\]+)", dockerfile_text)
        if not toolchain_match:
            errors.append("opencode4lunarwing/Dockerfile missing default Rust toolchain")
        elif toolchain_match.group(1) != EXPECTED_RUST_VERSION:
            errors.append(
                "opencode4lunarwing/Dockerfile Rust toolchain "
                f"{toolchain_match.group(1)!r} != expected {EXPECTED_RUST_VERSION!r}"
            )
    else:
        errors.append("opencode4lunarwing/Dockerfile missing")

    if OPENCODE2_DOCKERFILE.is_file():
        dockerfile_text = OPENCODE2_DOCKERFILE.read_text(encoding="utf-8")
        toolchain_match = re.search(r"--default-toolchain\s+([^\s\\]+)", dockerfile_text)
        if not toolchain_match:
            errors.append("opencode2.4lunarwing/Dockerfile missing default Rust toolchain")
        elif toolchain_match.group(1) != EXPECTED_RUST_VERSION:
            errors.append(
                "opencode2.4lunarwing/Dockerfile Rust toolchain "
                f"{toolchain_match.group(1)!r} != expected {EXPECTED_RUST_VERSION!r}"
            )
    else:
        errors.append("opencode2.4lunarwing/Dockerfile missing")

    if KIMI_DOCKERFILE.is_file():
        dockerfile_text = KIMI_DOCKERFILE.read_text(encoding="utf-8")
        toolchain_match = re.search(r"--default-toolchain\s+([^\s\\]+)", dockerfile_text)
        if toolchain_match and toolchain_match.group(1) != EXPECTED_RUST_VERSION:
            errors.append(
                "kimicode4lunarwing/Dockerfile Rust toolchain "
                f"{toolchain_match.group(1)!r} != expected {EXPECTED_RUST_VERSION!r}"
            )
    else:
        errors.append("kimicode4lunarwing/Dockerfile missing")

    if rust_image is not None:
        rust_tag, rust_digest = rust_image
        rust_image_version = rust_tag.split("-")[0]
        if rust_image_version != EXPECTED_RUST_VERSION:
            errors.append(
                f"defaults.yml .rust-job image version {rust_image_version!r} != expected "
                f"{EXPECTED_RUST_VERSION!r}"
            )

        if msrv_image is not None:
            msrv_tag, _ = msrv_image
            msrv_image_version = msrv_tag.split("-")[0]
            if msrv_image_version != EXPECTED_RUST_VERSION:
                errors.append(
                    f"defaults.yml .rust-msrv-job image version {msrv_image_version!r} != "
                    f"expected {EXPECTED_RUST_VERSION!r}"
                )
            if msrv_image != rust_image:
                errors.append(
                    "defaults.yml .rust-msrv-job image tag/digest must match .rust-job"
                )

        readme_text = README.read_text(encoding="utf-8") if README.is_file() else ""
        readme_digests = set(DIGEST_PATTERN.findall(readme_text))
        if rust_digest not in readme_digests:
            errors.append(
                f".gitlab/README.md does not reference Rust image digest "
                f"{rust_digest[:12]}... from defaults.yml"
            )

        stale_rust = re.findall(r"rust:1\.9[0-6](?:\.\d+)?-bookworm", readme_text)
        stale_rust = [t for t in stale_rust if t != f"rust:{rust_tag}"]
        if stale_rust:
            errors.append(
                f".gitlab/README.md references stale Rust image tags: {stale_rust}"
            )

        if TOOLCHAIN.is_file():
            toolchain_text = TOOLCHAIN.read_text(encoding="utf-8")
            channel_match = re.search(r'channel\s*=\s*"([^"]+)"', toolchain_text)
            if not channel_match:
                errors.append("ic/rust-toolchain.toml missing channel declaration")
            else:
                channel = channel_match.group(1)
                if channel != EXPECTED_RUST_VERSION:
                    errors.append(
                        f"ic/rust-toolchain.toml channel {channel!r} != expected "
                        f"{EXPECTED_RUST_VERSION!r}"
                    )
        else:
            errors.append("ic/rust-toolchain.toml missing")

    if errors:
        print("\n".join(f"ERROR: {error}" for error in errors), file=sys.stderr)
        return 1

    print(f"Validated {len(configs)} GitLab CI YAML files and local helper references.")
    return 0


def cli() -> int:
    """main() plus one clean error path for unreadable/unsupported YAML
    (MR !1647 review HP-5): a ValueError from load_yaml reports the file and
    the parser's problem on one ERROR line instead of a traceback."""
    try:
        return main()
    except ValueError as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(cli())
