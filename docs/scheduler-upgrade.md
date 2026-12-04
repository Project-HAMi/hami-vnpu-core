# Scheduler and DCMI upgrade / 调度与 DCMI 升级

## English

Install the matching `libvnpu.so` and executable `vnpu-dcmi` from the same build
in one directory. `NPU_DCMI_HELPER_PATH` can override the helper location; relative
paths are anchored to the library's load-time working directory. A missing helper
disables hardware observations, while Hook memory accounting remains active.

DCMI runs in a fresh query process supervised by a dedicated subreaper. The
supervisor cancels and reaps driver descendants on timeout, including detached
children. Queries resolve each physical NPU to its actual card/chip pair; an
unavailable mapping never falls back to another card. Hardware observations do
not replace Hook reservations. Helper callbacks do not register workers or elect
managers, including when `/etc/ld.so.preload` injects the library into the helper.

Time-sliced admission rounds have a five-second upper bound and completion-report
waits are capped at 500 ms. Losing progress after work starts releases the turn;
idle, incomplete, untimed or delayed reports do not train execution-time estimates.
The five-millisecond reporting-delay check measures each worker's entry into
measurement, before any SDK synchronization. Device-drain time after entry may
exceed five milliseconds without losing the sample, but must still complete
within the 500 ms report wait. Missing or stale entry timestamps reject the sample.
Waiting managers refresh their own liveness without extending another owner's
heartbeat. Generation checks fence replaced managers and reused slots. Spatial
managers maintain memory state without joining compute rotation. These deadlines
do not preempt a kernel already submitted to the device.

A timing sample is published only when every SDK timing call succeeds. A batch
that admits more than one stream in a context uses an untimed device drain,
rather than timing only its last stream or serializing application streams.
Failed timing falls back to that drain as well; if the drain itself fails, the
process exits with code 78 instead of publishing completion and submitting more
work. Single-stream batches retain the event-timing path.

New clients wait for a live, published manager lease with matching memory and
compute limits. Election and cleanup invalidate local readiness; a retained
`initialized` flag alone cannot authorize a client to reuse stale limits. This
check occurs at client startup, not on every allocation or kernel launch.

Normal tickets atomically bind a batch ID to the remaining balance. A worker
paused across a round change cannot spend a replacement batch's tickets using
its old snapshot. A rejected stale attempt returns to state/context initialization.

An upgrade from the original queue protocol or fenced protocols 2–6 requires a
coordinated restart. Protocol 7 uses Linux `CLOCK_MONOTONIC` microseconds for
heartbeats, the global turn watchdog and host-side report timestamps. Processes
sharing the global registry must use the same Linux time namespace. Processes
sharing a local file must also use the same PID namespace and the same global
registry. Global and local sizes are 2848 and 6768 bytes, respectively. The device
plugin's offsets and the local `initialized` values (0/1) remain compatible. The normal
ticket word at local offset 40 now stores the balance in its low 21 bits and the
batch ID in its upper 43 bits. Diagnostic readers must decode that word; old
workers must not share these files. Batch tags are never reused: after the maximum
43-bit batch ID, admission stays closed until a coordinated fresh-state restart.
The 32 per-worker measurement-entry timestamps remain at offset 6256.
A 32-entry admitted-launch count array starts at offset 6512. Workers publish
these counts with their completed reports. Timing averages exclude debited
reservations rejected by the admission post-check.
Permanent publication failure stops the manager and releases its lease through
supervisor cleanup before the next bounded election retry.
Use a filesystem supporting hard links for both shared-memory directories.
Keep shared files for the lifetime of participants on the current boot. After a
node reboot, start with fresh files before resuming workloads.

A fresh local file is sized before publishing its final path. An interrupted
creation can leave a temporary sibling, which does not block a later creator.
An existing file must have the expected size and is never resized. The policy
and quotas are bound to the local file before the first election and checked
again on takeover. The low word of each process owner is still its signed PID.
The former padding holds the low 32 bits of its procfs start time so the reaper
can reject a reused PID. If procfs identity is unavailable, reaping retains
an otherwise live owner's charge.

Normal and overdraft tickets require a fresh local manager heartbeat. If a fresh
lease is absent for five seconds after a waiting worker detects its loss, the
process exits with status 78.
Waiting for a live manager to receive its turn can take longer. A timing report
waits for admitted native launches in that context to return before placing its
tail event. The manager still has a bounded report deadline. An incompatible
registry or local configuration also exits with status 78.

1. Back up the workload configuration and installed artifacts. With KServe, pause
   the InferenceServices using the controller's stop mechanism.
2. Stop **all** participants sharing the physical card's registry. Verify that
   their processes and shared-memory mappings have exited.
3. Install both artifacts. Archive the old global registry and local state only
   after no process maps them. Never truncate or unlink live shared-memory files.
4. Resume the workloads and let the library create fresh state. Do not precreate
   empty registry files. Current paths append `.device-<physical-id>` to both base
   paths, including single-card deployments; derive them from actual runtime
   configuration rather than assuming logical device 0 is physical card 0.
5. Verify the loaded library hashes, Ready status, real inference, token/report
   progress and stable manager generations. Include concurrent requests and an
   idle-to-active transition for time-sliced policies.

For CPU coverage run `bash scripts/ci.sh`. The helper integration exercises the
actual binaries with a fake driver. In a disposable Ascend environment, run
`python3 test/ascend_dcmi_smoke.py --artifacts target/release --report smoke.json`;
also validate the intended framework and compute API paths on real hardware.

## 中文

将同一次构建的 `libvnpu.so` 和可执行的 `vnpu-dcmi` 安装到同一目录。
可用 `NPU_DCMI_HELPER_PATH` 指定 helper；相对路径以库加载时的工作目录为基准。
helper 缺失只停用硬件观测，Hook 内存记账继续生效。

DCMI 查询在全新进程中执行，由独立 subreaper 超时终止并回收驱动派生进程，
包括脱离进程组的子进程。每次查询先将物理 NPU 映射到真实 card/chip；映射失败
不会改查其他卡。硬件快照不覆盖 Hook 预留账本。helper 即使被系统预加载注入，
也不会注册 worker 或参与 manager 选举。

时分准入轮次最多五秒，完成报告等待最多 500 毫秒；开始后失去进展也会交出调度权。
空闲、不完整、未计时及延迟报告不更新执行时间估计。等待中的 manager 单独维持心跳，
代次校验防止被替换的 manager 修改继任者状态。spatial manager 只维护内存状态，
不参与计算轮转。这些期限不会抢占已提交的设备算子。
五毫秒延迟判断只计算 worker 进入测量前的等待；进入测量后的设备同步即使超过五毫秒，
仍可在 500 毫秒报告期限内提交有效样本。缺失或过期的测量入口时间戳会使样本失效。

只有全部 SDK 计时调用成功才发布有效耗时。同一 context 的批次准入多条 stream 时，
使用不计时的设备排空，避免只测最后一条流或强制改变应用流之间的执行顺序。
计时失败也回退到该排空路径；排空本身失败时进程以 78 退出，不会继续发布完成报告
并提交新工作。单 stream 批次仍使用原有事件计时路径。

新 client 会等待已发布且存活的 manager 租约，并核对显存和计算额度。
选主及清理会先撤销本地就绪标记，残留的 initialized 不能单独授权复用旧额度。
此检查只发生在 client 启动阶段，不会在每次分配或算子发射时查询进程状态。

普通令牌将批次号和余额绑定在同一个原子值中。跨轮次暂停的 worker 不能用旧快照
消耗新批次的令牌；过期尝试会重新检查状态并初始化当前批次的上下文。

旧队列协议及协议 2–6 升级到协议 7 必须协调停机。心跳、全局调度权看门狗和主机侧
上报时间均使用 Linux `CLOCK_MONOTONIC` 微秒。同一个全局注册表的参与者必须处在同一
Linux time namespace。共享本地文件的进程还必须处在同一 PID namespace，并使用同一个
全局注册表。全局和本地结构分别为 2848、6768 字节。设备插件的读取偏移和
`initialized` 的 0/1 取值保持兼容。本地偏移 40 的普通令牌字
改为低 21 位存余额、高 43 位存批次号；诊断工具必须解码，旧 worker 不能共享这些文件。
批次号不回绕复用，达到 43 位上限后停止准入，需要协调停机并重建共享状态。
32 个 worker 的测量入口时间戳仍从偏移 6256 开始。
偏移 6512 新增 32 个实际准入计数，与完成报告的 batch 一起发布。
耗时均值使用这些计数，排除扣款后被准入复核拒绝的预留。
永久发布失败会退出 manager，由 supervisor 清理租约后再按有界周期重试选主。
两个共享内存目录都需要支持硬链接。共享文件只供本次节点启动期间的参与者使用，
节点重启后应使用新文件恢复业务。

本地文件先定长再发布正式路径。创建者中途退出可能留下临时文件，后继可重新创建。
已有文件大小必须符合预期，运行时不会调整它。首次选主前会绑定策略和配额，接管时
复核。进程槽位的低 32 位仍为有符号 PID，原填充区记录 procfs 启动时间的低 32 位，
用于识别被复用的 PID。procfs 无法确认时，仍存活的进程保留其显存额度占用。

普通与透支准入均要求本地 manager 心跳有效。等待者发现租约失效，且持续五秒未恢复时，
进程以 78 退出。manager 仍存活时，
等待全局轮转可以超过十秒。同一 context 中已准入的 native launch 返回前，worker
不会插入批次结束事件。manager 等待报告仍有上限。注册表或本地配置不兼容也会以
78 退出。

按上述步骤备份配置、暂停同卡全部服务、确认映射退出，再安装成对产物并归档旧共享状态。
恢复时让库重新创建文件，注意当前路径追加 `.device-<物理卡 ID>`。
最后验证真实推理、令牌/报告推进、manager 代次及进程实际加载的库，不能只看 Pod Ready。
