# WI#1182 — What changed in CI after !3295?

The `external_worker_integration` suite finished **175–185 seconds faster**
in each of three matched comparisons. The two jobs together saved **5–414
runner-seconds**. The suite improvement repeats; the whole-job result depends
on other work, including compilation. This is evidence for acceptance check 2,
not a time limit or a claim that !3295 alone caused the total saving.

## Matched pipelines

Each row below sums one successful `rust-test-lib` job and one successful
`rust-test-libsql` job from the **same pipeline and SHA**, once. These are
runner-seconds (GitLab `duration`, excluding queue time), not elapsed pipeline
time. Deltas use unrounded job durations. The median pair went from **3628.03
to 3213.80 s**; the median of the three paired differences is **−242.11 s**.

| Before → after | Runner / manager | Mean other Rust jobs, default / libSQL | Whole pair (s) | Change (s) |
|---|---|---|---:|---:|
| 9933 → 9978 | 16 / 10 | 2.03 / 2.39 → 2.50 / 2.30 | 2450.91 → 2208.81 | −242.11 |
| 9936 → 9988 | 12 / 7 | 1.82 / 0.87 → 1.84 / 1.00 | 4317.21 → 4312.22 | −4.99 |
| 9941 → 9980 | 10 / 5 | 1.74 / 1.43 → 1.63 / 1.04 | 3628.03 → 3213.80 | −414.23 |

Selection from [the follow-up sample](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1182#note_32469):
match each leg on runner, manager, both cache outcomes and at most 0.5
difference in visible Rust-job overlap. Sum the intersection of the job's
start–finish interval with each other project `rust-*` job on that runner
and manager, then divide by this job's elapsed time. All missed the first
cache; only runner 10 restored the second. Compiler-cache requests were zero.
This retrospective proxy misses other projects and actual CPU, memory and
I/O contention. [Less closely matched runs](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1182#note_32365)
also show increases. The two failures elsewhere in 9980 were outside this pair.

## Job traces and cost breakdown

Default / libSQL order in each cell; times in seconds. **Cargo** adds all
`Finished … profile` durations, including the two later default-job profiles
(test and dev). **Tests** sums top-level `test result:` durations (`0 filtered
out` in these traces). Each job also prints a nested, filtered 3.50 s result
already inside its parent. **Main lib** is the largest library test binary,
included in Tests. Other runner time includes setup and teardown.

| Pipeline · SHA | Default / libSQL job | Whole | Cargo | Tests | Main lib | Main test names |
|---|---|---:|---:|---:|---:|---:|
| 9933 · `109bf1568` | [258503](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/258503) / [258504](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/258504) | 745.36 / 1705.55 | 464.52 / 911 | 254.99 / 760.14 | 192.02 / 204.65 | 6871 / 6839 |
| 9978 · `e3423ea40` | [260252](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/260252) / [260253](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/260253) | 727.19 / 1481.62 | 440.98 / 858 | 263.22 / 585.80 | 201.13 / 207.40 | 6895 / 6863 |
| 9936 · `d791fd83b` | [258626](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/258626) / [258627](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/258627) | 1478.62 / 2838.59 | 694.11 / 1399 | 691.58 / 1338.26 | 601.18 / 593.31 | 6871 / 6839 |
| 9988 · `22aeb6ab3` | [260572](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/260572) / [260573](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/260573) | 1579.22 / 2733.00 | 738.74 / 1438 | 733.17 / 1172.37 | 642.34 / 603.85 | 6893 / 6861 |
| 9941 · `3b34c146e` | [258796](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/258796) / [258797](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/258797) | 1238.52 / 2389.51 | 411.42 / 821 | 766.61 / 1501.83 | 704.65 / 677.72 | 6871 / 6839 |
| 9980 · `0a248321b` | [260334](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/260334) / [260335](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/260335) | 1172.23 / 2041.57 | 424.34 / 809 | 673.62 / 1151.68 | 612.62 / 596.44 | 6893 / 6861 |

Median pair totals: Cargo **1375.52 → 1298.98**, Tests **2029.84 → 1825.30**.
On runner 12 alone, Cargo rose by 83.63 s, the default job cost 100.60 s
more and libSQL cost 105.59 s less. Adding independent medians or crossing
jobs from different pipelines would hide that offset.

The Rust source, tests and build inputs compared against `69f4d8f31` before
and `065a30485` after match their respective baselines except for two extra
web route tests on 9978. The job definition, wrapper, manifest and lockfile
match throughout. The after trees carry the corrected !3295 implementation
(`8468681da`, merged as `277b9b0e7`). Both configurations gained 16 pairing
tests, five store-adapter tests and one backoff test, plus the two on 9978.

## Which waits changed?

The libSQL job runs the same 104 external-worker tests in the same order,
single-threaded. The suite column is its own `test result:` duration. The
other columns use the time from a named test line to the next trace line,
so they approximate waits, not CPU time. They are subsets of the suite,
not additional savings.

| Pipelines | External suite (s) | Six edited intervals (s) | Skipped-busy persistence alone (s) |
|---|---:|---:|---:|
| 9933 → 9978 | 425.42 → 250.39 | 270.572 → 95.201 | 135.522 → 14.771 |
| 9936 → 9988 | 451.08 → 275.43 | 271.408 → 97.305 | 136.344 → 15.749 |
| 9941 → 9980 | 453.42 → 268.77 | 272.106 → 96.433 | 137.060 → 15.157 |
| Median | **451.08 → 268.77** | **271.408 → 96.433** | **136.344 → 15.157** |

Match the six functions edited in `ic/tests/external_worker_integration.rs`:

- `cron_user_cancel_ends_tick_without_reentry`
- `cron_tick_abandoned_after_max_reentries`
- `cron_busy_rejection_retries_without_spending_reentry_budget`
- `cron_skipped_busy_tick_end_event_persists`
- `cron_pause_stops_pending_reentries`
- `cron_non_retryable_abandons_and_breaker_trips`

The shorter waits use the test clock seam. Production backoff is unchanged.
Each libSQL trace retains both feature-off HTML converter cases. The
`save_and_restore_roundtrip` helper runs once in `support_unit_tests`
instead of 26 times across integration binaries.
