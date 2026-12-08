# Spatial compute policy: design and validation

`NPU_SCHED_POLICY=spatial` selects cooperative CANN resource budgets. Set `NPU_COMPUTE_LIMIT` to a percentage or to `groups:N` for an exact core group count. `NPU_MEMORY_LIMIT_MB` controls HBM separately.

## Resource model

For each process and device, `spatial` budgets whole groups of cores in the
original Cube-to-Vector ratio. The greatest common divisor of the original core
counts gives the number of groups. With percentage input, the library applies
the requested percentage to that count and rounds up to a whole group.

```text
groups = gcd(physical_cube, physical_vector)
budget_groups = ceil(groups * percent / 100)
cube_budget = budget_groups * (physical_cube / groups)
vector_budget = budget_groups * (physical_vector / groups)
```

Every integer percentage in `1..=100` is accepted. A positive percentage
receives at least one group and 100% receives all groups. If the original counts
are coprime, one group spans the whole device.

| Physical Cube / Vector | Requested percentage | Cube budget | Vector budget |
| --- | ---: | ---: | ---: |
| 20 / 40 | 1 | 1 | 2 |
| 20 / 40 | 30 | 6 | 12 |
| 20 / 40 | 31 | 7 | 14 |
| 20 / 40 | 33 | 7 | 14 |
| 20 / 40 | 60 | 12 | 24 |
| 32 / 64 | 20 | 7 | 14 |

Budgets do not reserve disjoint physical core IDs. Each process receives its own budget, including multiple processes sharing one Pod's local SHM. HBM accounting remains shared. There is no Pod-wide aggregate compute limiter or priority ordering. Three rounded 33% budgets sum to 21 Cube / 42 Vector on 20 / 40 hardware; CANN still shares the physical device.

### Planning a full card

Pass the physical Cube and Vector counts and the intended share for every
participating process on a card to the [planner](../scripts/spatial-plan.py).

```bash
python3 scripts/spatial-plan.py --cube 32 --vector 64 first=20 second=30 third=50
```

The percentages must add up to 100. The planner rounds the ideal group counts
down, then awards remaining groups in descending order of fractional remainder.
Ties use the instance name. Every instance receives at least one group when the
device has enough groups. The output contains exact group and core budgets for
each instance. This example assigns 6, 10, and 16 groups, totaling 32 Cube and
64 Vector cores.

Use each instance's `compute_limit` result as its `NPU_COMPUTE_LIMIT` value. The
three processes use `groups:6`, `groups:10`, and `groups:16`. On identical cards
configured with one rank per workload per
card, reuse the same plan on each card. Include every device-using process in
the planned capacity. The launcher owns the complete plan and applies it at
process startup. The library validates each exact budget against the current
device's group count and reads it back before operators initialize. Replan and
restart affected processes when changing a running plan.

## Initialization and lifecycle

The ACL hooks call the real `aclrtSetDevice` or `aclrtSetCurrentContext`, then apply and read back the budgets before the call returns. Operators must initialize and perform resource-aware tiling afterwards. Intercepted allocation/submission entry points also check initialization, but that fallback cannot change a kernel that was already tiled.

The process/device cache retains original resource counts separately from the applied state, so a reference-counted device reset does not scale an already reduced count again. ACL resource resets restore the configured budgets. Later ACL device/stream setters are clamped to the cap; lower values are permitted. Missing required APIs, zero physical resource counts, and application/readback failures terminate with status 78.

The implementation uses PID-local bookkeeping and a thread-local recursion guard. It refuses device use in a fork child after the parent enters device initialization, including inherited callbacks. Spawn fresh workers and select the device before operator initialization. Successful ACL/runtime stream creation records the stream's device and Context; destruction, Context destruction and device reset invalidate those records. Explicit stream budgets work after multiple device initializations. Unknown non-default streams are refused because CANN 8.5.2 does not provide a general stream-to-device ownership query.

Spatial workers bypass time admission, NPU timing events, overdraft tickets, and global rotation. Their local manager does not register a global compute slot or modify another policy's turn. It retains per-card local heartbeat, process reaping, diagnostic DCMI discovery, and HBM accounting. The same memory setting is independently available on each physical card; see the [configuration reference](configuration.md).

## Compute-focused validation

These historical measurements use the implementation at `99ccd065cdd4a6958316d5497f149f76c3d06e0e`, library SHA-256 `fbecc746beb1afb82bbaca8a850d405ec141273bf90c5eeeee61c4e0328a9388`. Removing the rounding-error rejection leaves the measured 30% and 60% budgets unchanged; these are not benchmark reruns of the updated library. The pinned image is `sha256:d07f64804fe607058318139c929ee5acb6ff3ffa98ae582b425cfeda25c86ea2`, with Torch 2.10.0+cpu / torch_npu 2.10.0.post4 and CANN 9.1. The device is one Ascend 910B3, physical 20 Cube / 40 Vector.

Each case uses fresh processes, identical seeded BF16 inputs, preallocated output, 50 warmup calls per size, and four unscored pilot calls to calibrate approximately 50 ms batches. It runs one unprofiled 20-second formal window per size. Dual workers share a future monotonic start/deadline. Only complete batches inside that fixed window contribute to the primary rate; the crossing batch is retained as an upper bound. No replacement window or prorated FLOPs are used. A multiply-add counts as two operations, giving `2*N^3` FLOPs per square GEMM.

Only the existing six NPU resource/visibility variables are manually supplied. No framework, OMP/Torch thread, affinity, clock, or sysctl tuning is introduced. Outside the measured interval, a CPU FP32 reference using the full K dimension checks the output's top-left 16×16 elements. All sample correctness checks passed; this is not an exhaustive output check.

| Execution | GEMM M=N=K | 30% TFLOP/s | 60% TFLOP/s | 60% / 30% |
| --- | ---: | ---: | ---: | ---: |
| Separate solo runs | 4096 | 83.12 | 165.67 | 1.993× |
| Separate solo runs | 8192 | 82.68 | 160.09 | 1.936× |
| Concurrent 30% + 60% | 4096 | 75.52 | 151.07 | 2.001× |
| Concurrent 30% + 60% | 8192 | 69.49 | 138.92 | 1.999× |

Measured concurrent throughput is 8.81–9.15% lower for 4096 and 13.22–15.96% lower for 8192 than the corresponding sequential solo measurements. Aggregate concurrent rates are 226.59 and 208.41 TFLOP/s. This experiment does not isolate bandwidth, cache, scheduling, or clock effects. These differences are not overhead relative to native: no unlimited native baseline is included.

For every worker and size, crossing-batch FLOPs are less than 0.32% of complete-batch FLOPs; dual complete-batch intervals overlap for 99.61% of the common window. This coverage describes the measurement, not device utilization. Neither boundary accounting nor using Event spans instead of drained wall time removes the observed scaling or parallel-run decrease. Event spans can include stream idle time and are not automatically kernel-only time.

After all formal workers exit, separate fresh solo processes capture NPU-only diagnostics: 20 MatMuls per size and quota, with framework shapes/stack/memory instrumentation disabled. Parsing happens only after compute stops, on copied raw data in network-disabled containers exposing the management device without compute devices or preload.

| Quota | GEMM M=N=K | Mean MatMul device time | Cube blocks, all 20 tasks | Own-process compute gap |
| --- | ---: | ---: | ---: | ---: |
| 30% | 4096 | 1.647434 ms | 6 | 0.001335% |
| 30% | 8192 | 13.281001 ms | 6 | 0.000196% |
| 60% | 4096 | 0.828470 ms | 12 | 0.003138% |
| 60% | 8192 | 6.710022 ms | 12 | 0.000343% |

All 80 exported BF16 MatMulV3 tasks have unique hardware-task/launch connections; each quota has exactly 20 calls per size. Device and stream readbacks are 6 Cube / 12 Vector at 30% and 12 Cube / 24 Vector at 60%. The gap is the interval without an exported compute kernel of this process, within each size's first-start to last-end span. It is not whole-card idle time. These solo profiles do not directly measure overlap or explain interference between concurrent processes, and their timings never replace the formal score.

The results support near-proportional Cube scaling for these cooperating MatMuls with negligible submission gaps. Small-batch eager Qwen decode can remain limited by its Host execution/submission path, so similar token rates at 30% and 60% do not establish equal compute budgets. GEMM compute rates and inference token throughput describe different workloads.

The [structured benchmark summary](benchmarks/spatial-gemm-20261016.json) records exact rates and source/evidence hashes. Run ID: `c803dee631ca`. The retained raw archive has 423 regular members, including 422 individually verified data files; archive SHA-256: `86ab9602d397636d482370bff49a5ceb5808306d975efa9999d358ba85cc371c`. Independent integer/Fraction accounting, all 80 trace connections, and 13 protocol/integrity checks passed. Compute/parse containers were removed and deployed library hashes stayed unchanged.

## Spatial operating boundaries

Successful intercepted ACL/runtime Context creation also applies the device budget before returning. Select the intended device or Context before operator initialization. The allocation/submission fallback cannot repair work already tiled with the full hardware resource count.

Spatial resource setters/resetters initialize the budget before the requested operation. An invalid device can therefore terminate with status 78 instead of returning the native parameter error; native setter-error preservation applies to successfully initialized valid devices.

Code references: [ACL hook coverage](../crates/hook/src/hook.rs), [device validation and resource setters](../crates/hook/src/spatial.rs). CANN's [context programming model](https://www.hiascend.com/doc_center/source/en/CANNCommunityEdition/900/programug/acldevg/runtime_doc_dev_0001.html) documents context creation and thread association.

Processes sharing local SHM must share one PID namespace as well as policy/configuration: manager election and process slots use numeric PIDs. The hardware tests use the host PID namespace and do not qualify arbitrary containers with colliding PIDs. Use a fresh local SHM file when switching policies or upgrading its layout.

Operators must honor CANN resource budgets. Arbitrary Vector/custom kernels, graph execution, direct lower-level resource resets remain subject to workload validation. Do not reduce arbitrary launch dimensions: this can skip work. The implemented contract is a cooperative per-process budget; it does not assign exclusive core IDs, enforce Pod-wide aggregate compute, or guarantee utilization percentages or priority fairness.
