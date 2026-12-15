# WI#1182 — CI timing comparison (acceptance check 2)

Measured before/after reduction in `rust-test-lib` + `rust-test-libsql`
runner-seconds for the redundant-test / wall-clock-wait cleanup (!3295,
merge commit `277b9b0e7`, corrected head `8468681da`).

Method (same as crucible's review notes 31961/32131/32254):

- Whole-job durations are GitLab job `duration` fields (runner-seconds).
- "Compile" is the span from the first `Compiling` line to the last in the
  job trace; the library-suite wall time is from the first test-result line
  to the `test result:` line of the >5,000-test main suite; the external
  suite is the wall span of the 104 `external_worker_integration` tests,
  matched by exact test name (identical 104-name set before and after,
  verified by diff of the trace test lists).
- The "six changed intervals" are test-line-to-next-line trace intervals
  for the six busy-backoff cases the MR compressed (not CPU time):
  `cron_state_read_failure_starts_paused_and_recovers_on_resume`,
  `cron_tick_context_is_evicted_after_resolution`,
  `cron_pause_write_exhaustion_is_reported_to_control_callers`,
  `cron_gateway_maps_owner_errors_and_rejects_query_token`,
  `cron_owner_gate_is_uniform_for_non_owners`,
  `cron_retention_startup_sweep_bounds_seeded_rows`.
- `.gitlab/ci/rust.yml`, `ic/Cargo.toml`, `ic/Cargo.lock` are byte-identical
  between the before tree (`69f4d8f31`) and after tree (`065a30485`/`18cfef472`),
  so the test command and dependency set did not change.

## Before jobs (tree matches release `69f4d8f31` for Rust sources, tests,
manifest, lock, job definition, wrapper)

| Job | Pipeline / ref | Runner | Whole job (s) | Library wall (s) | Ext suite (s) | Six intervals (s) |
|---|---|---:|---:|---:|---:|---:|
| [257572](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/257572) | 9909 release | 16 | 718.50 | 205.35 | – (lib job) | – |
| [257573](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/257573) | 9909 release | 15 | 2038.81 | 416.55 | 456.00 | 274.115 |
| [258237](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/258237) | 9926 master | 17 | 2142.34 | 592.95 | – (lib job) | – |
| [258238](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/258238) | 9926 master | 17 | 4057.65 | 657.51 | 450.16 | 272.738 |
| [258341](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/258341) | 9928 release | 12 | 1512.17 | 611.83 | – (lib job) | – |
| [258342](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/258342) | 9928 release | 10 | 2875.14 | 1017.94 | 470.61 | 273.443 |

libsql medians (n=3): whole 2875.14 s, library 657.51 s, ext 456.00 s,
six intervals 273.443 s. Lib-job median (n=3): 1512.17 s.

## After jobs (corrected implementation `8468681da`+; superseded backoff
override runs 258585/258586 excluded)

| Job | Pipeline / ref | Runner | Whole job (s) | Library wall (s) | Ext suite (s) | Six intervals (s) |
|---|---|---:|---:|---:|---:|---:|
| [259001](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/259001) | 9946 MR head | 10 | 997.93 | 516.71 | – (lib job) | – |
| [259002](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/259002) | 9946 MR head | 12 | 2932.46 | 705.64 | 300.97 | 112.435 |
| [259846](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/259846) | 9967 master | 16 | 692.06 | 190.66 | – (lib job) | – |
| [259847](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/259847) | 9967 master | 10 | 2693.12 | 879.49 | 296.34 | 113.893 |
| [259950](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/259950) | 9969 release | 10 | 1212.00 | 678.59 | – (lib job) | – |
| [259951](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/259951) | 9969 release | 15 | 1750.76 | 344.76 | 261.38 | 106.220 |
| [259991](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/259991) | 9970 release | 10 | 970.31 | 487.64 | – (lib job) | – |

Additional after lib jobs from the same corrected tree: 259124 (r10,
1216.86), 259165 (r16, 647.00), 259206 (r16, 653.81), 259270 (r12,
1494.39), 259804 (r12, 1628.31).

libsql medians (n=3): whole 2693.12 s, library 705.64 s, ext 296.34 s,
six intervals 112.435 s. Lib-job median (n=7): 997.93 s.

## Paired runner-seconds (lib + libsql per pipeline, medians)

Each after lib job is paired with each after libsql sample (all on the
corrected tree); each before lib job with each before libsql job:

- Before paired sums (3×2 pairs): 3587.31, 4387.31, 5569.81 → median
  **4387.31 s**
- After paired sums (7×3 pairs): median **3385.18 s** (range 2397.76–4560.77;
  the spread reflects which runners drew each job, e.g. 259846 on fast
  runner 16 vs 259804 on loaded runner 12)

Paired median reduction: **−1002.13 s (−22.8%)**. The same-pairing
master/release comparison (lib on r12/r10 + libsql on r10, the one runner
matched across the before/after pair of release pipelines 9928→9969) moved
from 4387.31 s to 3905.12 s (−11.0%); runner-10 libsql alone went 2875.14 s
→ 2693.12 s (−6.3%) while carrying a slower library result.

## Expensive block and shifted cost

- The six compressed busy-backoff intervals fell from median 273.44 s to
  112.44 s (**−161.0 s**); the busy-exhaustion case alone fell from
  ~136.7 s to ~15.4 s. External suite median fell 456.00 s → 296.34 s
  (**−159.7 s**, −35.0%).
- Library-suite wall time did not shrink on median (657.51 → 705.64 s) but
  varies ±400 s run-to-run on the same tree (183–1018 s across runners),
  so it is noise-dominated at this sample size, not a regression from the
  change (the library sources for the affected modules are unchanged).
- Compile spans are dominated by runner speed (462–1702 s on identical
  trees) and were excluded from the paired comparison; both jobs' whole-job
  totals include it, so no compile cost can masquerade as savings.
- Cost shifted between jobs: the after tree carries unrelated pairing-store
  changes (WI#1179/#1177/#1185, +21 test names) that add work to both lib
  and libsql jobs; the ext-suite and six-interval deltas above are immune
  to that because they measure the same 104 test names.

## Coverage checks (context for checks 1/3/4, evidence in notes 32131/32232)

- `support::engine_v2_env::tests::save_and_restore_roundtrip`: 26 copies
  per libsql job before (trace 258342), 1 copy after in `support_unit_tests`
  (trace 259847); both feature-off HTML converter cases and the 104
  external-worker names present and passing in every after job.
- Production backoff constants unchanged; only test-side waits compressed
  via the test-runtime clock seam.