#!/bin/sh
set -eu

: "${CI_COMMIT_SHA:?}"
: "${CI_JOB_ID:?}"
: "${CI_PIPELINE_ID:?}"
: "${CI_PROJECT_DIR:?}"
: "${CI_REGISTRY:?}"
: "${CI_REGISTRY_IMAGE:?}"
: "${CI_REGISTRY_PASSWORD:?}"
: "${CI_REGISTRY_USER:?}"

if [ "$#" -ne 1 ]; then
    echo "usage: build-worker-image.sh pebble|opencode|opencode2|kimi|lunardepth" >&2
    exit 2
fi

case "$1" in
    pebble)
        image_name=worker-pebble
        context=.
        dockerfile_dir=pebble4lunarwing
        # CY-4 precedent (see the opencode2 block): build-read inputs hash
        # into worker-inputs. The builder stage COPYs and `cargo test`s the
        # whole bridge src tree; the runtime stage COPYs both entrypoints
        # (the legacy launcher and the WI#454 split launcher) and the WI#324
        # MCP registration config.
        input_files='pebble4lunarwing/Dockerfile
pebble4lunarwing/Cargo.toml
pebble4lunarwing/Cargo.lock
pebble4lunarwing/entrypoint.sh
pebble4lunarwing/entrypoint-split.sh
pebble4lunarwing/config/settings.json
pebble4lunarwing/src/bridge.rs
pebble4lunarwing/src/executor.rs
pebble4lunarwing/src/health.rs
pebble4lunarwing/src/main.rs
pebble4lunarwing/src/mcp_shim.rs
pebble4lunarwing/src/protocol.rs
pebble4lunarwing/src/task_runner.rs
pebble4lunarwing/src/tool_proxy.rs
pebble4lunarwing/src/workspace_path.rs
pebble4lunarwing/upstream/Cargo.lock
pebble4lunarwing/patches/wi477-request-events.patch
pebble4lunarwing/scripts/verify_upstream_lock.py
pebble4lunarwing/scripts/toolchain-profile.sh
pebble4lunarwing/scripts/rustup-wrapper.sh
pebble4lunarwing/scripts/pebble-self-update-guard.sh
pebble4lunarwing/scripts/worker-download-retry.sh'
        source_ref=2d0f3786cbebb705cbd4f6212b0aaf47d8d8590b
        build_args="PEBBLE_REF=2d0f3786cbebb705cbd4f6212b0aaf47d8d8590b
WITH_TOOLCHAINS=false
SOURCE_REVISION=$CI_COMMIT_SHA"
        ;;
    opencode)
        image_name=worker-opencode
        context=opencode4lunarwing
        dockerfile_dir=opencode4lunarwing
        # WI#467: the models.dev snapshot is compiled into the binary and the
        # guard script executes during the build (CY-4 precedent: build-read
        # inputs and build-executed scripts must hash into worker-inputs).
        # WI#529: the mode-normalization RUN now executes the real
        # entrypoint-task-setup.sh as the task uid against the baked config,
        # so both are build-read inputs.
        # WI#1167: this list is the complete set of local files the Dockerfile
        # copies from its own build context (opencode4lunarwing/), in any
        # stage — the runtime launchers, every file beneath the copied
        # scripts/ and config/ trees, and the nine suites the build executes.
        # validate_config.py (OPENCODE_CONTEXT_COPY_LANES) recomputes that set
        # from the Dockerfile and fails ci-config on any omission, so a new
        # copied file must join this list in the same commit.
        input_files='opencode4lunarwing/Dockerfile
opencode4lunarwing/agent_comm_protocol.json
opencode4lunarwing/config/opencode.json
opencode4lunarwing/entrypoint-split.sh
opencode4lunarwing/entrypoint-task-setup.sh
opencode4lunarwing/entrypoint.sh
opencode4lunarwing/health_server.py
opencode4lunarwing/models-dev/api.json
opencode4lunarwing/scripts/bridge_auth.ts
opencode4lunarwing/scripts/check_models_dev_snapshot.py
opencode4lunarwing/scripts/lunarwing_bridge.ts
opencode4lunarwing/scripts/lunarwing_bridge_test.ts
opencode4lunarwing/scripts/lunarwing_runtime.ts
opencode4lunarwing/scripts/lunarwing_tool_plugin.ts
opencode4lunarwing/scripts/lunarwing_tool_plugin_test.ts
opencode4lunarwing/scripts/lunarwing_tool_proxy.ts
opencode4lunarwing/scripts/lunarwing_tool_proxy_test.ts
opencode4lunarwing/scripts/opencode_result.ts
opencode4lunarwing/scripts/opencode_result_test.ts
opencode4lunarwing/scripts/opencode_task_executor.ts
opencode4lunarwing/scripts/opencode_task_executor_test.ts
opencode4lunarwing/scripts/path_expand_test.ts
opencode4lunarwing/scripts/smoke_test.ts
opencode4lunarwing/scripts/study_notes_config.py
opencode4lunarwing/scripts/study_notes_config_test.py
opencode4lunarwing/scripts/task_identity.ts
opencode4lunarwing/scripts/task_identity_test.ts
opencode4lunarwing/scripts/task_prompt_test.ts
opencode4lunarwing/scripts/task_runner.ts
opencode4lunarwing/scripts/task_runner_client.ts
opencode4lunarwing/scripts/task_runner_runtime.ts
opencode4lunarwing/scripts/task_runner_test.ts
opencode4lunarwing/scripts/tsconfig.json
opencode4lunarwing/scripts/worker-download-retry.sh
opencode4lunarwing/scripts/workspace_path.ts'
        source_ref=f4e363c8295fa90a03dddc451882fffe8fbce357
        build_args="OPENCODE_VERSION=v1.19.6
OPENCODE_REF=f4e363c8295fa90a03dddc451882fffe8fbce357
WITH_TOOLCHAINS=false
SOURCE_REVISION=$CI_COMMIT_SHA"
        ;;
    opencode2)
        image_name=worker-opencode2
        context=opencode2.4lunarwing
        dockerfile_dir=opencode2.4lunarwing
        # WI#357 exposure-policy inputs executed by the build (CY-4
        # precedent: build-executed scripts must hash into worker-inputs):
        # the wrapper is installed over the binary path, the assert runs
        # against the lane + built binary, and the compile-out patch runs
        # against the upstream checkout; their self-tests execute in-image.
        # Also covers the WI#369 SDK-surface gate files and the WI#324
        # tool-proxy relay/plugin/bridge sources plus every bun suite the
        # Dockerfile self-test chain executes (KL-13).
        # WI#1167: the complete set of local files the Dockerfile copies from
        # its own build context (opencode2.4lunarwing/), in any stage — the
        # runtime launchers, every file beneath the copied scripts/ and config/
        # trees (including the nested lunarwing_tool_plugin/index.ts) and the
        # 18 suites the build executes. validate_config.py
        # (OPENCODE_CONTEXT_COPY_LANES) recomputes that set from the
        # Dockerfile and fails ci-config on any omission.
        input_files='opencode2.4lunarwing/Dockerfile
opencode2.4lunarwing/agent_comm_protocol.json
opencode2.4lunarwing/config/managed/opencode.json
opencode2.4lunarwing/config/opencode2.json
opencode2.4lunarwing/entrypoint-split.sh
opencode2.4lunarwing/entrypoint.sh
opencode2.4lunarwing/health_server.py
opencode2.4lunarwing/scripts/prepare_reproducible_build.py
opencode2.4lunarwing/scripts/prepare_reproducible_build_test.py
opencode2.4lunarwing/scripts/path_expand_test.ts
opencode2.4lunarwing/scripts/opencode_result.ts
opencode2.4lunarwing/scripts/opencode_result_test.ts
opencode2.4lunarwing/scripts/sdk_surface.ts
opencode2.4lunarwing/scripts/sdk_surface_assert.ts
opencode2.4lunarwing/scripts/sdk_surface_test.ts
opencode2.4lunarwing/scripts/sdk_surface_assert_test.ts
opencode2.4lunarwing/scripts/tsconfig.sdk-surface.json
opencode2.4lunarwing/scripts/gate-env.d.ts
opencode2.4lunarwing/scripts/opencode_task_executor.ts
opencode2.4lunarwing/scripts/opencode_task_executor_test.ts
opencode2.4lunarwing/scripts/bridge_auth.ts
opencode2.4lunarwing/scripts/lunarwing_runtime.ts
opencode2.4lunarwing/scripts/lunarwing_bridge.ts
opencode2.4lunarwing/scripts/lunarwing_bridge_test.ts
opencode2.4lunarwing/scripts/lunarwing_tool_proxy.ts
opencode2.4lunarwing/scripts/lunarwing_tool_proxy_test.ts
opencode2.4lunarwing/scripts/lunarwing_tool_plugin/index.ts
opencode2.4lunarwing/scripts/smoke_test.ts
opencode2.4lunarwing/scripts/study_notes_config.py
opencode2.4lunarwing/scripts/study_notes_config_test.py
opencode2.4lunarwing/scripts/task_prompt_test.ts
opencode2.4lunarwing/scripts/task_runner.ts
opencode2.4lunarwing/scripts/task_runner_client.ts
opencode2.4lunarwing/scripts/task_runner_runtime.ts
opencode2.4lunarwing/scripts/task_runner_test.ts
opencode2.4lunarwing/scripts/workspace_path.ts
opencode2.4lunarwing/scripts/lunarwing_tool_plugin_test.ts
opencode2.4lunarwing/scripts/opencode-exposure-guard.sh
opencode2.4lunarwing/scripts/exposure_policy_assert.py
opencode2.4lunarwing/scripts/exposure_policy_assert_test.py
opencode2.4lunarwing/scripts/console_policy_eval.py
opencode2.4lunarwing/scripts/console_policy_eval_runner.ts
opencode2.4lunarwing/scripts/console_policy_eval_test.py
opencode2.4lunarwing/scripts/console_instruction_probe.mjs
opencode2.4lunarwing/scripts/image_config_policy.py
opencode2.4lunarwing/scripts/image_config_policy_test.py
opencode2.4lunarwing/scripts/entrypoint_config_test.py
opencode2.4lunarwing/scripts/compile_out_remote_tunnel.py
opencode2.4lunarwing/scripts/compile_out_remote_tunnel_test.py
opencode2.4lunarwing/scripts/runtime_smoke.py
opencode2.4lunarwing/scripts/runtime_smoke_test.py
opencode2.4lunarwing/scripts/runtime_smoke_entrypoint.sh
opencode2.4lunarwing/scripts/config_integrity.py
opencode2.4lunarwing/scripts/config_integrity_test.py
opencode2.4lunarwing/scripts/worker-download-retry.sh'
        source_ref=d98c6c183c72d0f9aa66108721b2a27c04936df2
        # WI#357 run-106 GJ-3(a): the checkout's wrapper digest, compared by
        # the in-image --image-filesystem assert against the installed wrapper.
        # Detects accidental drift; an adversarial Dockerfile can still defeat
        # it. The durable out-of-band verification is WI#425 Ask 1 (the tar
        # filesystem export + worker-opencode2-exposure-verify job below).
        wrapper_file="$CI_PROJECT_DIR/opencode2.4lunarwing/scripts/opencode-exposure-guard.sh"
        wrapper_anchor=$(sha256sum < "$wrapper_file") || {
            echo "cannot hash $wrapper_file" >&2; exit 1;
        }
        wrapper_anchor=${wrapper_anchor%% *}
        case "$wrapper_anchor" in
            *[!0-9a-f]*) echo "invalid wrapper sha256 for $wrapper_file" >&2; exit 1 ;;
        esac
        [ "${#wrapper_anchor}" -eq 64 ] || {
            echo "invalid wrapper sha256 for $wrapper_file" >&2; exit 1;
        }
        build_args="OPENCODE_VERSION=v2.5.1
OPENCODE_REF=d98c6c183c72d0f9aa66108721b2a27c04936df2
WITH_TOOLCHAINS=false
LUNARWING_WRAPPER_SHA256=$wrapper_anchor
SOURCE_REVISION=$CI_COMMIT_SHA"
        ;;
    kimi)
        image_name=worker-kimi
        context=kimicode4lunarwing
        dockerfile_dir=kimicode4lunarwing
        # CY-4 precedent (see the opencode2 block): build-read inputs hash
        # into worker-inputs. The builder stage npm-ci's scripts/, compiles
        # and executes every scripts/*.ts, and the in-build test gate reads
        # entrypoint.sh, hooks/ and config/; the CLI install cross-checks
        # kimi-cli/package.json against KIMI_CODE_VERSION. Runtime COPYs also
        # ship health_server.py, task_runner_bind.py (WI#454 NL-7) and
        # agent_comm_protocol.json (IL-1).
        # The Dockerfile's `COPY scripts/*.ts` glob means a new bridge source
        # must join this list in the same commit (validate_config.py enforces it).
        # WI#1159: source_ref is the commit 2.9.0 was published from (the
        # upstream tag peels to it and the npm provenance statement names it),
        # so the lane's provenance record carries a commit, not an npm version.
        # WI#1190: kimi-cli/source-ref.json and kimi-cli/verify-source-ref.mjs
        # are COPYed into both stages; the map ties that commit to
        # KIMI_CODE_VERSION and the gate enforces it inside the image, so both
        # are build inputs and must hash into worker-inputs.sha256.
        input_files='kimicode4lunarwing/Dockerfile
kimicode4lunarwing/entrypoint.sh
kimicode4lunarwing/entrypoint-split.sh
kimicode4lunarwing/entrypoint-task-setup.sh
kimicode4lunarwing/health_server.py
kimicode4lunarwing/task_runner_bind.py
kimicode4lunarwing/agent_comm_protocol.json
kimicode4lunarwing/config/config.toml
kimicode4lunarwing/hooks/headless_command_guard.mjs
kimicode4lunarwing/kimi-cli/package.json
kimicode4lunarwing/kimi-cli/package-lock.json
kimicode4lunarwing/kimi-cli/source-ref.json
kimicode4lunarwing/kimi-cli/verify-source-ref.mjs
kimicode4lunarwing/scripts/package.json
kimicode4lunarwing/scripts/package-lock.json
kimicode4lunarwing/scripts/tsconfig.json
kimicode4lunarwing/scripts/disable_kimi_feedback.ts
kimicode4lunarwing/scripts/entrypoint_split_test.ts
kimicode4lunarwing/scripts/entrypoint_config_test.ts
kimicode4lunarwing/scripts/entrypoint_supervisor_test.ts
kimicode4lunarwing/scripts/exposure_policy_assert.py
kimicode4lunarwing/scripts/exposure_policy_assert_test.py
kimicode4lunarwing/scripts/guard_config.ts
kimicode4lunarwing/scripts/guard_config_test.ts
kimicode4lunarwing/scripts/headless_command_guard_deletion_test.ts
kimicode4lunarwing/scripts/headless_command_guard_helpers.ts
kimicode4lunarwing/scripts/headless_command_guard_pipes_test.ts
kimicode4lunarwing/scripts/headless_command_guard_redirect_test.ts
kimicode4lunarwing/scripts/headless_command_guard_test.ts
kimicode4lunarwing/scripts/headless_command_guard_words_test.ts
kimicode4lunarwing/scripts/kimi_cli_contract_test.ts
kimicode4lunarwing/scripts/kimi_result.ts
kimicode4lunarwing/scripts/kimi_result_test.ts
kimicode4lunarwing/scripts/kimi_task_executor.ts
kimicode4lunarwing/scripts/kimi_task_executor_test.ts
kimicode4lunarwing/scripts/lunarwing_bridge.ts
kimicode4lunarwing/scripts/lunarwing_bridge_test.ts
kimicode4lunarwing/scripts/lunarwing_mcp_server.ts
kimicode4lunarwing/scripts/lunarwing_mcp_server_test.ts
kimicode4lunarwing/scripts/lunarwing_runtime.ts
kimicode4lunarwing/scripts/lunarwing_runtime_test.ts
kimicode4lunarwing/scripts/lunarwing_tool_proxy.ts
kimicode4lunarwing/scripts/lunarwing_tool_proxy_test.ts
kimicode4lunarwing/scripts/path_expand_test.ts
kimicode4lunarwing/scripts/smoke_test.ts
kimicode4lunarwing/scripts/task_identity.ts
kimicode4lunarwing/scripts/task_identity_test.ts
kimicode4lunarwing/scripts/task_runner.ts
kimicode4lunarwing/scripts/task_runner_test.ts
kimicode4lunarwing/scripts/task_runner_client.ts
kimicode4lunarwing/scripts/task_runner_client_test.ts
kimicode4lunarwing/scripts/task_prompt_test.ts
kimicode4lunarwing/scripts/workspace_path.ts
kimicode4lunarwing/scripts/worker-download-retry.sh'
        source_ref=914549ff404ade6c8ff5d55ad23c8d9c4fbf3e58
        build_args="KIMI_CODE_VERSION=2.9.0
KIMI_SOURCE_REF=914549ff404ade6c8ff5d55ad23c8d9c4fbf3e58
WITH_TOOLCHAINS=false
SOURCE_REVISION=$CI_COMMIT_SHA"
        ;;
    lunardepth)
        image_name=worker-lunardepth
        context=lunardepth4lunarwing
        dockerfile_dir=lunardepth4lunarwing
        input_files='lunardepth4lunarwing/AGENTS.md
lunardepth4lunarwing/README.md
lunardepth4lunarwing/Dockerfile
lunardepth4lunarwing/docker-compose.yml
lunardepth4lunarwing/.env.example
lunardepth4lunarwing/agent_comm_protocol.json
lunardepth4lunarwing/entrypoint.sh
lunardepth4lunarwing/entrypoint-split.sh
lunardepth4lunarwing/entrypoint-task-setup.sh
lunardepth4lunarwing/health_server.py
lunardepth4lunarwing/health_server_test.py
lunardepth4lunarwing/config/lunarwing-lane.patch.yml
lunardepth4lunarwing/config/home-cordis.patch.yml
lunardepth4lunarwing/config/home.env
lunardepth4lunarwing/patches/wi902-worker-test-timeouts.patch
lunardepth4lunarwing/scripts/package.json
lunardepth4lunarwing/scripts/package-lock.json
lunardepth4lunarwing/scripts/tsconfig.json
lunardepth4lunarwing/scripts/lunarwing_runtime.ts
lunardepth4lunarwing/scripts/lunarwing_runtime_test.ts
lunardepth4lunarwing/scripts/lunarwing_bridge.ts
lunardepth4lunarwing/scripts/lunarwing_bridge_test.ts
lunardepth4lunarwing/scripts/lunardepth_task_runner.ts
lunardepth4lunarwing/scripts/lunardepth_task_runner_test.ts
lunardepth4lunarwing/scripts/task_runner_client.ts
lunardepth4lunarwing/scripts/workspace_path.ts
lunardepth4lunarwing/scripts/workspace_path_test.ts
lunardepth4lunarwing/scripts/effective_config_assert.ts
lunardepth4lunarwing/scripts/effective_config_assert_test.ts
lunardepth4lunarwing/scripts/profile_template.ts
lunardepth4lunarwing/scripts/sandbox_smoke.ts
lunardepth4lunarwing/scripts/smoke_test.ts
lunardepth4lunarwing/scripts/render_overlay.py
lunardepth4lunarwing/scripts/render_overlay_test.py
lunardepth4lunarwing/scripts/exposure_policy_assert.py
lunardepth4lunarwing/scripts/exposure_policy_assert_test.py
lunardepth4lunarwing/scripts/assert_cross_spawn_fixed.py
lunardepth4lunarwing/scripts/assert_cross_spawn_fixed_test.py
lunardepth4lunarwing/scripts/image_config_policy.py
lunardepth4lunarwing/scripts/image_config_policy_test.py
lunardepth4lunarwing/scripts/runtime_smoke.py
lunardepth4lunarwing/scripts/runtime_smoke_test.py
lunardepth4lunarwing/scripts/runtime_smoke_entrypoint.sh
lunardepth4lunarwing/scripts/dsh-exposure-guard.sh
lunardepth4lunarwing/scripts/deploy_build_approval.py
lunardepth4lunarwing/scripts/deploy_build_approval_test.py
lunardepth4lunarwing/scripts/harden_image_modes.sh
lunardepth4lunarwing/scripts/prepare_lockfile_deploy.py
lunardepth4lunarwing/scripts/prepare_lockfile_deploy_test.py
lunardepth4lunarwing/scripts/verify_deployed_closure.ts
lunardepth4lunarwing/scripts/verify_deployed_closure_test.ts
lunardepth4lunarwing/scripts/verify_exposure_out_of_band.py
lunardepth4lunarwing/scripts/verify_exposure_out_of_band_test.py
lunardepth4lunarwing/scripts/worker-download-retry.sh'
        source_ref=8f89753706848b079ed39820c8e6f49ec3fe456e
        build_args="LUNARDEPTH_REPOSITORY=https://git.lunarwing.org/lunarwing/lunardepth.git
LUNARDEPTH_REF=8f89753706848b079ed39820c8e6f49ec3fe456e
LUNARDEPTH_COMPATIBILITY_REF=17aef23e05cc074c8621d38d159d77d25cb348ca
LUNARDEPTH_MODEL_ROUTING_REF=8c610180c84a2f4c27fb2958e6e7dab9e48d476b
LUNARDEPTH_PROFILE_SCHEMA_VERSION=1
WITH_TOOLCHAINS=false
SOURCE_REVISION=$CI_COMMIT_SHA"
        ;;
    *) echo "unknown worker: $1" >&2; exit 2 ;;
esac

candidate_tag="${CI_COMMIT_SHA}-${CI_PIPELINE_ID}-${CI_JOB_ID}"
candidate_ref="${CI_REGISTRY_IMAGE}/${image_name}:${candidate_tag}"
rebuild_ref="${candidate_ref}-rebuild"
metadata_file="$CI_PROJECT_DIR/worker-image-metadata.json"
rebuild_metadata_file="$CI_PROJECT_DIR/worker-image-rebuild-metadata.json"
inputs_file="$CI_PROJECT_DIR/worker-inputs.sha256"
env_file="$CI_PROJECT_DIR/worker-image.env"
source_date_epoch=$(git -C "$CI_PROJECT_DIR" show -s --format=%ct "$CI_COMMIT_SHA")
case "$source_date_epoch" in
    '' | *[!0-9]*) echo "invalid source commit timestamp" >&2; exit 1 ;;
esac
build_args="$build_args
SOURCE_DATE_EPOCH=$source_date_epoch"

mkdir -p "$HOME/.docker"
auth=$(printf '%s:%s' "$CI_REGISTRY_USER" "$CI_REGISTRY_PASSWORD" | base64 | tr -d '\n')
printf '{"auths":{"%s":{"auth":"%s"}}}\n' "$CI_REGISTRY" "$auth" > "$HOME/.docker/config.json"

: > "$inputs_file"
printf '%s\n' "$input_files" > "$CI_PROJECT_DIR/worker-input-files.txt"
while IFS= read -r input_file; do
    if [ -n "$input_file" ]; then
        checksum=$(sha256sum "$CI_PROJECT_DIR/$input_file" | cut -d ' ' -f 1)
        printf '%s  %s\n' "$checksum" "$input_file" >> "$inputs_file"
    fi
done < "$CI_PROJECT_DIR/worker-input-files.txt"
{
    printf 'source_ref  %s\n' "$source_ref"
    printf 'source_sha  %s\n' "$CI_COMMIT_SHA"
    printf 'source_date_epoch  %s\n' "$source_date_epoch"
} >> "$inputs_file"
printf '%s\n' "$build_args" > "$CI_PROJECT_DIR/worker-build-args.txt"

build_image() {
    output_ref=$1
    output_metadata=$2
    clean=$3
    set -- buildctl-daemonless.sh build --progress=plain
    [ "$clean" = true ] && set -- "$@" --no-cache
    set -- "$@" \
        --frontend dockerfile.v0 \
        --local "context=$CI_PROJECT_DIR/$context" \
        --local "dockerfile=$CI_PROJECT_DIR/$dockerfile_dir" \
        --opt filename=Dockerfile \
        --metadata-file "$output_metadata" \
        --output "type=image,name=$output_ref,push=true,oci-mediatypes=false,rewrite-timestamp=true"
    # WI#425: the opencode2 candidate additionally exports its filesystem
    # (multiple --output flags, BuildKit >= 0.13; pinned v0.25.1) for the
    # out-of-band exposure-policy verification job.
    [ -n "${build_image_extra_output:-}" ] && set -- "$@" --output "$build_image_extra_output"
    while IFS= read -r build_arg; do
        [ -n "$build_arg" ] && set -- "$@" --opt "build-arg:$build_arg"
    done < "$CI_PROJECT_DIR/worker-build-args.txt"
    "$@"
}

metadata_digest() {
    awk -F'"' '/"containerimage.digest"/ { print $4; exit }' "$1"
}

# Bounded retries for transient registry push, Debian snapshot and download flakes.
# BuildKit fetches a jwt/auth token per push, and several worker candidates
# pushing at once trip GitLab's 429 rate limit at the very last step — pipeline
# 5984 lost the opencode, opencode2 and kimi candidates (and, by cascade, their
# scans) to one such burst, and pipeline 6212 lost the kimi candidate to a
# sustained 429 burst that outlasted the original 4-attempt/3-minute window.
# Registry PUT/PATCH 499 and 502/503/504 responses are in the same transient
# class; 401/403/404 refusals still fail immediately. Pipeline 7855's
# 60-second upload cut is the edge/runner incident tracked in WI#706; this
# retry does not resolve that incident or the separate artifact upload cut.
# Pipeline 7174 instead lost the opencode candidate after a stalled
# snapshot.debian.org apt step was killed. The build is deterministic and the
# retry reuses the layer cache, so only the narrow observed transient
# signatures are retried; a genuine build failure exits on the first attempt.
# The publication jobs keep their pinned `retry: 0` (no blind whole-job
# re-run) — these retries fire only inside the job.
#
# Exponential backoff with jitter desynchronizes concurrent worker pushes:
# when kimi/opencode/opencode2 all hit the 429 at once, identical delays
# would make them retry in lockstep and re-trip the rate limit together.
# The jitter is derived from CI_JOB_ID (run-205 NQ-2): the job shell's PID
# lands on nearly the same value in every fresh candidate container (in
# 6327 the pebble, opencode2 and kimi candidates all retried at the same
# 43 s delay), while concurrent candidates always carry distinct job ids,
# so each retrying candidate lands at a different offset.
#
# Pipeline 6252's burst ran 19 minutes and outlasted the previous
# 6-attempt/~15-minute window (opencode and pebble each burned all six, and
# their scans then stopped at the "worker-image.env is missing" guard). Eight
# attempts from a 45 s base give 45+90+180+360+720+1440+2880 = 5715 s
# (~95.25 minutes) of sleeping. Adding the full snapshot (120+300 s) and
# download (60+60 s) ladders and eleven maximum jitters gives
# 5715 + 420 + 120 + 11*29 = 6574 s per build phase. This is conservative:
# all three ladders share the eight-attempt limit. The Dockerfile helper adds
# at most 20 + 40 + 2*9 = 78 s per wrapped download; Kimi and LunarDepth each
# wrap four, so even 8*4*78 = 2496 s more gives 9070 s of sleeps per phase.
# That is below the roughly 10000 s cap observed on runner cccccc (YAML: 8 h),
# not a wall-clock bound for the job: candidate and clean rebuild each get a
# ladder, and executing the builds also takes time. Dockerfile apt calls
# still have their own 240/1200 s limits (WI#1176 raised the install bound
# from 600 s after a contended dpkg unpack outran it on runner 13).
# The final attempt on any ladder is never followed by another delay.
#
# WI#1235: pipeline 10257 (tag v2.2.5.1, job 270185) lost the kimi candidate
# AFTER BuildKit had finished: all 20 runtime steps were DONE, the manifest push
# completed at 03:35:59 UTC, worker-image-metadata.json carried the pushed
# digest sha256:caf294c2..., and eight seconds later the rootless buildkitd
# died — buildctl-daemonless.sh printed "could not connect to
# unix:///run/user/1000/buildkit/buildkitd.sock after 10 trials" with an empty
# log dump. Runner cccccc was running two concurrent rootless builds, so memory
# pressure is the likely trigger: a runner-side flake, not a build error. None
# of the three classified signatures matched it, so the job failed on attempt 1
# with a completed, published image and recovery was a manual retry (job
# 270315 rebuilt cleanly from cache).
#
# Two candidate approaches were offered; this implements the first and
# deliberately rejects the second.
#  1. Verify before failing (implemented). BuildKit writes the metadata digest
#     only after solve and push complete, so a well-formed digest the registry
#     still serves under this exact reference proves the attempt published its
#     image; the attempt is then treated as successful. Every registry refusal
#     (401/403/404), an unreachable registry and a digest mismatch fail closed
#     on the first attempt — a genuine build failure cannot reach this path,
#     because it never pushed a manifest.
#  2. Classify the signature as transient (rejected). Both approaches are
#     scoped to a push that already completed, and once the verification above
#     is authoritative the retry ladder has no valid trigger left: a refusal or
#     a mismatch must fail closed, and a socket loss with no recorded digest
#     proves nothing was published, so rebuilding it silently would mask the
#     very failure the ladder is meant to bound. Retrying after a failed
#     verification would also re-read a metadata file left by the previous
#     attempt and could accept an image this attempt never pushed. The
#     metadata file is therefore truncated before every attempt, so the
#     verification can only ever see a digest the current attempt wrote.
#     Recovery for the unprovable case stays a manual retry, as it was for
#     job 270185's sibling 270315.
_bwr_max_attempts=8
_bwr_base_delay=45
_bwr_snapshot_max_attempts=3
_bwr_download_max_attempts=3
push_attempt_log="$CI_PROJECT_DIR/.worker-push-attempt.log"
push_attempt_rc="$CI_PROJECT_DIR/.worker-push-attempt.rc"

transient_push_failure() {
    if grep -qE 'failed to fetch oauth token|429 Too Many Requests' "$push_attempt_log"; then
        return 0
    fi
    grep -E 'unexpected status from (PUT|PATCH) request to https://[^/]+/v2/.*: (499|502|503|504)([ :]|$)' "$push_attempt_log" |
        grep -qF "https://${CI_REGISTRY}/v2/"
}

transient_snapshot_failure() {
    if grep -qE 'Failed to fetch https?://snapshot\.debian\.org|Some index files failed to download|Unable to fetch some archives' "$push_attempt_log"; then
        return 0
    fi
    if grep -qE "Temporary failure resolving 'snapshot\.debian\.org'|Could not connect to snapshot\.debian\.org" "$push_attempt_log"; then
        return 0
    fi
    # buildctl exits 1 when BuildKit kills a RUN step, while the step's own
    # trace says "exit code: 137" or "exit code: 124". Match the quoted
    # process command itself so an unrelated compile kill is never retried
    # merely because an earlier Dockerfile step named the snapshot host.
    # BuildKit escapes inner double quotes as \" in that trace (pipeline 7174,
    # job 156769), so a bare [^"]* stops before the snapshot URL; allow
    # backslash-escaped characters inside the quoted command.
    grep -qE 'process "([^"\\]|\\.)*snapshot\.debian\.org([^"\\]|\\.)*" did not complete successfully: exit code: (137|124)' "$push_attempt_log"
}

# WI#862: find the failed RUN in BuildKit plain progress, then read only
# its timestamped output, not the command header or duplicated error footer.
# Wrapped steps require the helper's terminal, exit-code-matched signal:
# a download can recover and then a test in the same RUN can fail.
# The pre-helper partial checkout in job 204104 is the narrow legacy case:
# require its terminal promisor failure with a matching RPC transport error.
transient_download_failure() {
    awk '
        NR == FNR {
            if ($0 ~ /^#[0-9]+ ERROR: process ".*" did not complete successfully: exit code: [0-9]+$/) {
                if (failed && failed != $1) ambiguous = 1
                failed = $1
                status = $NF
                wrapped = /[[:space:]]wdr_retry[[:space:]]/
                partial_clone = !wrapped && status == 128 &&
                    index($0, "git clone --filter=blob:none --no-checkout ") &&
                    index($0, " checkout --detach ")
            }
            next
        }
        $1 == failed && sub(/^#[0-9]+ -?[0-9]+(\.[0-9]+)? /, "") && NF {
            sub(/\r$/, "")
            last = $0
            if ($0 ~ /^error: RPC failed; curl (18|52|55|56|92)( |$)/) {
                rpc_drop = 1
            } else if ($0 !~ /^fatal: (expected .packfile.|could not fetch [0-9a-f]+ from promisor remote)$/) {
                rpc_drop = 0
            }
        }
        END {
            if (!failed || ambiguous) exit 1
            if (wrapped) {
                marker = "worker-download-retry: transient download retries exhausted (exit " status ")"
                exit (last != marker)
            }
            exit !(partial_clone && rpc_drop && last ~ /^fatal: could not fetch [0-9a-f]+ from promisor remote$/)
        }
    ' "$push_attempt_log" "$push_attempt_log"
}

# WI#1235: prove that the reference the attempt pushed still serves the digest
# BuildKit recorded. $1 is the reference, $2 the digest read from the metadata
# file. Only a registry answer that names this exact digest succeeds; every
# refusal, an unreachable registry and a mismatch fail closed.
registry_serves_digest() {
    _rsd_ref=$1
    _rsd_digest=$2
    case "$_rsd_digest" in
        sha256:????????????????????????????????????????????????????????????????) ;;
        *) return 1 ;;
    esac
    case "$_rsd_ref" in
        "${CI_REGISTRY_IMAGE}/"*) ;;
        *) return 1 ;;
    esac
    # Fail closed rather than tripping `set -u` on an unset variable: this
    # runs on every non-zero exit that left a metadata file behind.
    [ -n "${CI_SERVER_HOST:-}" ] || return 1
    _rsd_repo=$_rsd_ref
    case "$_rsd_repo" in
        "$CI_REGISTRY"/*) _rsd_repo=${_rsd_repo#"$CI_REGISTRY"/} ;;
    esac
    _rsd_repo=${_rsd_repo%:*}
    _rsd_tag=${_rsd_ref##*:}
    _rsd_auth=$(printf '%s:%s' "$CI_REGISTRY_USER" "$CI_REGISTRY_PASSWORD" | base64 | tr -d '\n')
    _rsd_token=$(wget -q -T 30 -O - \
        --header "Authorization: Basic ${_rsd_auth}" \
        "https://${CI_SERVER_HOST}/jwt/auth?service=container_registry&scope=repository:${_rsd_repo}:pull" \
        2>/dev/null | sed -n 's/.*"token" *: *"\([^"]*\)".*/\1/p') || _rsd_token=""
    if [ -z "$_rsd_token" ]; then
        echo "WARN: could not obtain a registry pull token to verify the pushed digest" >&2
        return 1
    fi
    # The manifest's own digest is the registry's Docker-Content-Digest
    # response header, not a body field: a docker v2 manifest body opens with
    # the config descriptor, so reading its first "digest" would compare the
    # image config against the manifest digest and never match. The body is
    # saved and parsed only to confirm a manifest really came back.
    _rsd_headers="$CI_PROJECT_DIR/.worker-manifest-headers"
    _rsd_body="$CI_PROJECT_DIR/.worker-manifest-body"
    if ! wget -q -T 30 -O "$_rsd_body" -S \
        --header "Authorization: Bearer ${_rsd_token}" \
        --header 'Accept: application/vnd.docker.distribution.manifest.v2+json' \
        "https://${CI_REGISTRY}/v2/${_rsd_repo}/manifests/${_rsd_tag}" \
        2>"$_rsd_headers"; then
        rm -f "$_rsd_body" "$_rsd_headers"
        echo "WARN: the registry did not return a manifest for the pushed tag" >&2
        return 1
    fi
    if ! grep -q '"config"' "$_rsd_body" 2>/dev/null; then
        rm -f "$_rsd_body" "$_rsd_headers"
        echo "WARN: the registry answer for the pushed tag is not an image manifest" >&2
        return 1
    fi
    # wget -S indents every response header line by two spaces, so the
    # pattern must allow leading whitespace and must not anchor the digest
    # itself to the start of the line.
    _rsd_actual=$(tr -d '\r' <"$_rsd_headers" |
        sed -n 's/^[[:space:]]*[Dd]ocker-[Cc]ontent-[Dd]igest:[[:space:]]*\(sha256:[0-9a-f]\{64\}\).*/\1/p' |
        sed -n '1p')
    rm -f "$_rsd_body" "$_rsd_headers"
    if [ "$_rsd_actual" != "$_rsd_digest" ]; then
        echo "WARN: the registry serves ${_rsd_actual:-no digest} for the pushed tag, not $_rsd_digest" >&2
        return 1
    fi
    return 0
}

build_image_with_retry() {
    _bwr_ref=$1
    _bwr_meta=$2
    _bwr_clean=$3
    _bwr_attempt=1
    _bwr_snapshot_attempt=1
    _bwr_download_attempt=1
    while [ "$_bwr_attempt" -le "$_bwr_max_attempts" ]; do
        : > "$push_attempt_rc"
        # WI#1235: a retry must never verify a digest an earlier attempt left
        # behind, so each attempt starts with an empty metadata file.
        : > "$_bwr_meta"
        # tee keeps the build streaming into the job trace; the brace group
        # records build_image's real exit status because the pipeline's own
        # exit status is tee's (no pipefail in POSIX sh).
        { build_image "$_bwr_ref" "$_bwr_meta" "$_bwr_clean" 2>&1 ||
            printf '%s\n' "$?" > "$push_attempt_rc"; } | tee "$push_attempt_log"
        if [ ! -s "$push_attempt_rc" ]; then
            rm -f "$push_attempt_log" "$push_attempt_rc"
            return 0
        fi
        IFS= read -r _bwr_status < "$push_attempt_rc"
        # WI#1235: a completed, published build outlives a post-push daemon
        # death. The metadata digest exists only after solve and push, so a
        # registry that still serves that exact digest for this reference
        # proves the attempt succeeded; anything else falls through and fails
        # closed on the ladder below.
        if [ -s "$_bwr_meta" ] &&
            registry_serves_digest "$_bwr_ref" "$(metadata_digest "$_bwr_meta")"; then
            echo "image build attempt $_bwr_attempt/$_bwr_max_attempts exited $_bwr_status after publishing $(metadata_digest "$_bwr_meta"); the registry still serves that digest, so the attempt succeeded" >&2
            rm -f "$push_attempt_log" "$push_attempt_rc"
            return 0
        fi
        if [ "$_bwr_attempt" -lt "$_bwr_max_attempts" ] && transient_push_failure; then
            _bwr_base=$((_bwr_base_delay * (1 << (_bwr_attempt - 1))))
            _bwr_jitter=$(( CI_JOB_ID % 30 ))
            _bwr_delay=$((_bwr_base + _bwr_jitter))
            echo "registry push attempt $_bwr_attempt/$_bwr_max_attempts hit a transient registry push error; retrying in ${_bwr_delay}s" >&2
            sleep "$_bwr_delay"
            _bwr_attempt=$((_bwr_attempt + 1))
        elif [ "$_bwr_attempt" -lt "$_bwr_max_attempts" ] &&
            [ "$_bwr_snapshot_attempt" -lt "$_bwr_snapshot_max_attempts" ] &&
            transient_snapshot_failure; then
            case "$_bwr_snapshot_attempt" in
                1) _bwr_base=120 ;;
                *) _bwr_base=300 ;;
            esac
            _bwr_jitter=$(( CI_JOB_ID % 30 ))
            _bwr_delay=$((_bwr_base + _bwr_jitter))
            echo "retrying after a transient snapshot.debian.org failure (attempt $_bwr_snapshot_attempt/$_bwr_snapshot_max_attempts) in ${_bwr_delay}s" >&2
            sleep "$_bwr_delay"
            _bwr_snapshot_attempt=$((_bwr_snapshot_attempt + 1))
            _bwr_attempt=$((_bwr_attempt + 1))
        elif [ "$_bwr_attempt" -lt "$_bwr_max_attempts" ] &&
            [ "$_bwr_download_attempt" -lt "$_bwr_download_max_attempts" ] &&
            transient_download_failure; then
            # WI#862: a dropped connection while a pinned input downloads.
            # The base is short because the Dockerfile helper inside the step
            # already retried three times; this covers what it exhausted.
            _bwr_base=60
            _bwr_jitter=$(( CI_JOB_ID % 30 ))
            _bwr_delay=$((_bwr_base + _bwr_jitter))
            echo "transient download failure (attempt $_bwr_download_attempt/$_bwr_download_max_attempts); retrying in ${_bwr_delay}s" >&2
            sleep "$_bwr_delay"
            _bwr_download_attempt=$((_bwr_download_attempt + 1))
            _bwr_attempt=$((_bwr_attempt + 1))
        else
            echo "image build attempt $_bwr_attempt/$_bwr_max_attempts failed (exit $_bwr_status); not retrying" >&2
            rm -f "$push_attempt_log" "$push_attempt_rc"
            return "$_bwr_status"
        fi
    done
}

# Download and compare only the first differing layer pair. Diagnosis remains
# best-effort: registry or archive failures cannot hide the digest mismatch.
print_first_layer_file_diff() {
    _file_token=$1
    _file_repo=$2
    _file_candidate=$3
    _file_rebuild=$4
    _file_tmp=$5
    if [ -z "$_file_candidate" ] || [ -z "$_file_rebuild" ]; then
        return 0
    fi
    echo "INFO: fetching the first differing layer pair for a per-file comparison (best effort)" >&2
    if ! wget -q -T 120 -O "$_file_tmp/candidate-layer.tar.gz" \
        --header "Authorization: Bearer ${_file_token}" \
        "https://${CI_REGISTRY}/v2/${_file_repo}/blobs/${_file_candidate}"; then
        echo "WARN: could not fetch the candidate layer — per-file diagnosis unavailable" >&2
        return 0
    fi
    if ! wget -q -T 120 -O "$_file_tmp/rebuild-layer.tar.gz" \
        --header "Authorization: Bearer ${_file_token}" \
        "https://${CI_REGISTRY}/v2/${_file_repo}/blobs/${_file_rebuild}"; then
        echo "WARN: could not fetch the rebuild layer — per-file diagnosis unavailable" >&2
        return 0
    fi
    if ! mkdir -p "$_file_tmp/candidate-root" "$_file_tmp/rebuild-root" ||
        ! tar -xzf "$_file_tmp/candidate-layer.tar.gz" -C "$_file_tmp/candidate-root" ||
        ! tar -xzf "$_file_tmp/rebuild-layer.tar.gz" -C "$_file_tmp/rebuild-root"; then
        echo "WARN: could not unpack the differing layers — per-file diagnosis unavailable" >&2
        return 0
    fi
    if ! (cd "$_file_tmp/candidate-root" && find . -type f -exec sha256sum {} + | sort -k 2,2) \
        >"$_file_tmp/candidate-files"; then
        return 0
    fi
    if ! (cd "$_file_tmp/rebuild-root" && find . -type f -exec sha256sum {} + | sort -k 2,2) \
        >"$_file_tmp/rebuild-files"; then
        return 0
    fi
    echo "INFO: first differing layer file hashes (at most 200 diff lines)" >&2
    diff -u "$_file_tmp/candidate-files" "$_file_tmp/rebuild-files" | sed -n '1,200p' >&2 || true
}

# Best-effort layer-level diagnosis for a candidate/rebuild digest mismatch
# (work item #177): fetch both manifests from the project registry with the
# job's registry credentials, then report whether the divergence is in the
# layer digests or the image config, and print a diff pinpointing the first
# differing entry. Nothing here may mask the real failure, so every step is
# guarded and the function only ever emits informational output.
print_reproducibility_diagnosis() {
    _diag_image=$1
    _diag_cand_tag=$2
    _diag_rebuild_tag=$3
    _diag_full="${CI_REGISTRY_IMAGE}/${_diag_image}"
    case "$_diag_full" in
        "$CI_REGISTRY"/*) _diag_repo=${_diag_full#"$CI_REGISTRY"/} ;;
        *) _diag_repo=$_diag_full ;;
    esac
    echo "INFO: fetching candidate and rebuild manifests from the registry for a layer-level comparison (best effort)" >&2
    _diag_auth=$(printf '%s:%s' "$CI_REGISTRY_USER" "$CI_REGISTRY_PASSWORD" | base64 | tr -d '\n')
    _diag_token=$(wget -q -T 30 -O - \
        --header "Authorization: Basic ${_diag_auth}" \
        "https://${CI_SERVER_HOST}/jwt/auth?service=container_registry&scope=repository:${_diag_repo}:pull" \
        2>/dev/null | sed -n 's/.*"token" *: *"\([^"]*\)".*/\1/p') || _diag_token=""
    if [ -z "$_diag_token" ]; then
        echo "WARN: could not obtain a registry pull token — diagnosis unavailable" >&2
        return 0
    fi
    _diag_manifest() {
        wget -q -T 30 -O - \
            --header "Authorization: Bearer ${_diag_token}" \
            --header 'Accept: application/vnd.docker.distribution.manifest.v2+json' \
            "https://${CI_REGISTRY}/v2/${_diag_repo}/manifests/$1" 2>/dev/null || return 1
    }
    _diag_cand_manifest=$(_diag_manifest "$_diag_cand_tag") || _diag_cand_manifest=""
    _diag_rebuild_manifest=$(_diag_manifest "$_diag_rebuild_tag") || _diag_rebuild_manifest=""
    if [ -z "$_diag_cand_manifest" ] || [ -z "$_diag_rebuild_manifest" ]; then
        echo "WARN: could not fetch the candidate/rebuild manifests — diagnosis unavailable" >&2
        return 0
    fi
    # Docker manifests serialize the config descriptor before the layers, so
    # the first digest is the config digest and the rest are the layers.
    _diag_cand_digests=$(printf '%s\n' "$_diag_cand_manifest" | grep -o '"digest" *: *"sha256:[0-9a-f]*"' | sed 's/.*"sha256:/sha256:/;s/"$//')
    _diag_rebuild_digests=$(printf '%s\n' "$_diag_rebuild_manifest" | grep -o '"digest" *: *"sha256:[0-9a-f]*"' | sed 's/.*"sha256:/sha256:/;s/"$//')
    _diag_cand_config=$(printf '%s\n' "$_diag_cand_digests" | sed -n '1p')
    _diag_rebuild_config=$(printf '%s\n' "$_diag_rebuild_digests" | sed -n '1p')
    _diag_cand_layers=$(printf '%s\n' "$_diag_cand_digests" | sed '1d' | grep -c .)
    _diag_rebuild_layers=$(printf '%s\n' "$_diag_rebuild_digests" | sed '1d' | grep -c .)
    echo "INFO: candidate config ${_diag_cand_config} (${_diag_cand_layers} layers); rebuild config ${_diag_rebuild_config} (${_diag_rebuild_layers} layers)" >&2
    _diag_tmp=$(mktemp -d /tmp/worker-diagnosis.XXXXXX) || return 0
    printf '%s\n' "$_diag_cand_digests" | sed '1d' >"$_diag_tmp/candidate-layers"
    printf '%s\n' "$_diag_rebuild_digests" | sed '1d' >"$_diag_tmp/rebuild-layers"
    if diff -q "$_diag_tmp/candidate-layers" "$_diag_tmp/rebuild-layers" >/dev/null; then
        echo "INFO: all layer digests are identical — the divergence is in the image config" >&2
        _diag_cand_config_json=$(wget -q -T 30 -O - \
            --header "Authorization: Bearer ${_diag_token}" \
            "https://${CI_REGISTRY}/v2/${_diag_repo}/blobs/${_diag_cand_config}" 2>/dev/null) || _diag_cand_config_json=""
        _diag_rebuild_config_json=$(wget -q -T 30 -O - \
            --header "Authorization: Bearer ${_diag_token}" \
            "https://${CI_REGISTRY}/v2/${_diag_repo}/blobs/${_diag_rebuild_config}" 2>/dev/null) || _diag_rebuild_config_json=""
        if [ -n "$_diag_cand_config_json" ] && [ -n "$_diag_rebuild_config_json" ]; then
            printf '%s' "$_diag_cand_config_json" | tr ',' '\n' >"$_diag_tmp/candidate-config"
            printf '%s' "$_diag_rebuild_config_json" | tr ',' '\n' >"$_diag_tmp/rebuild-config"
            echo "INFO: image config diff (one field per line)" >&2
            diff -u "$_diag_tmp/candidate-config" "$_diag_tmp/rebuild-config" >&2 || true
        else
            echo "WARN: could not fetch the image configs for diffing" >&2
        fi
    else
        echo "INFO: layer digest diff follows (hunk headers are 1-based layer indexes, counting from the first image layer)" >&2
        diff -u "$_diag_tmp/candidate-layers" "$_diag_tmp/rebuild-layers" >&2 || true
        _diag_index=1
        while [ "$_diag_index" -le "$_diag_cand_layers" ] && [ "$_diag_index" -le "$_diag_rebuild_layers" ]; do
            _diag_cand_layer=$(sed -n "${_diag_index}p" "$_diag_tmp/candidate-layers")
            _diag_rebuild_layer=$(sed -n "${_diag_index}p" "$_diag_tmp/rebuild-layers")
            if [ "$_diag_cand_layer" != "$_diag_rebuild_layer" ]; then
                print_first_layer_file_diff "$_diag_token" "$_diag_repo" \
                    "$_diag_cand_layer" "$_diag_rebuild_layer" "$_diag_tmp"
                break
            fi
            _diag_index=$((_diag_index + 1))
        done
    fi
    rm -rf "$_diag_tmp"
    return 0
}

# WI#425: export the opencode2 candidate's final filesystem as tar, preserving
# the uid/gid/mode headers that BuildKit's local directory exporter rewrites.
# The verify job checks those headers and the checkout-owned bytes out of band.
#
# WI#1128: every candidate exports the same way, because the candidate jobs have
# only BuildKit — no podman or docker — so the built-image capability probe
# (.gitlab/scripts/verify-worker-ssh-client.py) cannot run the image and must
# inspect its exported filesystem instead. The tar is the only per-lane image
# content CI holds, and a client installed in a stage the runtime image never
# copies is simply absent from it: the discarded-stage hole #1097 acceptance
# item 2 leaves open.
export_file="$CI_PROJECT_DIR/$1-rootfs.tar"
if [ -n "$export_file" ]; then
    rm -f "$export_file"
    build_image_extra_output="type=tar,dest=$export_file"
fi

build_image_with_retry "$candidate_ref" "$metadata_file" false
digest=$(metadata_digest "$metadata_file")
case "$digest" in
    sha256:????????????????????????????????????????????????????????????????) ;;
    *) echo "BuildKit did not report a valid image digest" >&2; exit 1 ;;
esac
build_image_extra_output=""
if [ -n "$export_file" ] && [ ! -s "$export_file" ]; then
    echo "BuildKit tar export did not produce a filesystem archive" >&2
    exit 1
fi

build_image_with_retry "$rebuild_ref" "$rebuild_metadata_file" true
rebuild_digest=$(metadata_digest "$rebuild_metadata_file")
if [ "$rebuild_digest" != "$digest" ]; then
    echo "clean rebuild digest mismatch: $rebuild_digest != $digest" >&2
    print_reproducibility_diagnosis "$image_name" "$candidate_tag" "${candidate_tag}-rebuild"
    exit 1
fi

{
    printf 'WORKER_IMAGE_NAME=%s\n' "$image_name"
    printf 'WORKER_CANDIDATE_TAG=%s\n' "$candidate_tag"
    printf 'WORKER_IMAGE_REF=%s\n' "$candidate_ref"
    printf 'WORKER_IMAGE_DIGEST=%s\n' "$digest"
    printf 'WORKER_REBUILD_REF=%s\n' "$rebuild_ref"
    printf 'WORKER_REBUILD_DIGEST=%s\n' "$rebuild_digest"
} > "$env_file"

printf 'Published reproducible candidate %s@%s\n' "$candidate_ref" "$digest"
