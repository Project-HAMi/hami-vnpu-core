# Testing and CI / 测试与 CI

## English

### Build the release library

The [release jobs](../.github/workflows/ci.yml) build the complete Rust workspace
and verify SDK exports against real CANN runtime and DCMI libraries. They use the same
[Dockerfile](../dockerfiles/Dockerfile) and [Make target](../Makefile) as local
builds, following the container-build approach used by
[HAMi-core](https://github.com/Project-HAMi/HAMi-core/blob/main/.github/workflows/build-src.yml).

Install Git, Make, Docker and Docker Buildx, then run from the repository root:

```sh
make build-in-docker
cd dist && sha256sum -c SHA256SUMS
```

The official image supports Linux AMD64 and ARM64. The Make target selects the
host architecture by default. To select a target explicitly and keep both
architectures' output separate:

```sh
make build-in-docker PLATFORM=linux/amd64 OUT_DIR=dist/amd64
make build-in-docker PLATFORM=linux/arm64 OUT_DIR=dist/arm64
```

Use a native builder for each target, or configure Docker Buildx emulation for
the other architecture. The build requires network access to pull the SDK image
and install the toolchain; it does not require an NPU, a driver kernel module,
cluster credentials or repository secrets.

| Build input | Pinned value |
| --- | --- |
| Official SDK image | `quay.io/ascend/cann:8.5.2-910b-ubuntu22.04-py3.11` |
| Image digest | `sha256:093e4003c81ef9795a0c1019f6df46e0823ef38ba15ab68c5ed2b236b4a1d64b` |
| CANN | `8.5.2` |
| SDK image system and target architectures | Ubuntu 22.04, Linux AMD64 and ARM64 |
| Official HDK driver user libraries | `25.5.1` |
| HDK AMD64 package SHA256 | `f64012342cdf72d44f527efdef1304af41aedc73b202bf0d91243d21765555f7` |
| HDK ARM64 package SHA256 | `1573563e63cb893cf3049ae31259eb8d6c31ec859be82c3c4a9c5846eea372b5` |
| Rust | `1.94.0` |
| Rust dependencies | Repository `Cargo.lock`, enforced with `--locked` |

The image digest identifies the multi-architecture SDK image index even if its
tag changes; Docker selects the requested architecture's image. The
[official CANN image source](https://github.com/Ascend/cann-container-image/blob/main/cann/8.5.2-910b-ubuntu22.04-py3.11/Dockerfile)
documents its contents. The build downloads the
official HDK 25.5.1 package matching the target architecture:
[AMD64 (`x86-64`)](https://ascend-repo.obs.cn-east-2.myhuaweicloud.com/Ascend%20HDK/Ascend%20HDK%2025.5.1/Ascend-hdk-910b-npu-driver_25.5.1_linux-x86-64.run)
or [ARM64 (`aarch64`)](https://ascend-repo.obs.cn-east-2.myhuaweicloud.com/Ascend%20HDK/Ascend%20HDK%2025.5.1/Ascend-hdk-910b-npu-driver_25.5.1_linux-aarch64.run).
It checks the architecture-specific package hash pinned in the Dockerfile and
extracts only its user libraries with `--noexec`.
It does not install a kernel driver. HDK 25.5.x is listed in the
[official CANN 8.5.2 compatibility table](https://www.hiascend.com/document/detail/zh/canncommercial/900/releasenote/release-notes.md).

The build uses real CANN libraries under `/usr/local/Ascend/cann-8.5.2/lib64`
and DCMI under `/usr/local/Ascend/driver/lib64/driver`, with driver dependencies
under `lib64/driver` and `lib64/common`. Release verification checks the selected real SDK exports and rejects
eager CANN/runtime/DCMI dependencies in `libvnpu.so`. The driver version above describes the
user libraries present at build time; choose the deployed host driver according
to the workload's CANN and hardware compatibility requirements. Set `OUT_DIR`
to change the export location, for example `make build-in-docker OUT_DIR=out`.

The exported directory contains:

| File | Purpose |
| --- | --- |
| `dist/libvnpu.so` | Release shared library for the selected architecture, for deployment into a compatible workload container. |
| `dist/vnpu-dcmi` | Matching executable helper for isolated, bounded DCMI observations. Install beside the library. |
| `dist/build-info.json` | Source commit, Rust/Cargo versions, pinned SDK image, CANN version metadata, SDK library hashes, ELF dependencies, hook exports and SDK API availability. |
| `dist/SHA256SUMS` | Checksums for both runtime artifacts and build metadata. |

Before export, [release verification](../scripts/ci/verify-release.py) checks the
ELF architecture and shared-object type, required hook and SDK exports, and
`ldd -r` resolution of system dependencies. CANN/runtime/DCMI symbols are
resolved lazily and must not appear in `DT_NEEDED`. It requires
and records the spatial-policy APIs, because spatial is the default policy.
`build-info.json` also records missing optional Graph and asynchronous timing APIs.
These checks do not initialize CANN or DCMI and do not execute NPU kernels.

CI runs this build independently on native runners:

| Target | Runner | Uploaded artifact |
| --- | --- | --- |
| Linux AMD64 (`x86_64`) | `ubuntu-24.04` | `libvnpu-cann8.5.2-amd64` |
| Linux ARM64 (`aarch64`) | `ubuntu-24.04-arm` | `libvnpu-cann8.5.2-arm64` |

Each artifact contains the four files above. The build containers remain Ubuntu
22.04. Deploy each library with matching-architecture system libraries and
compatible CANN/driver libraries; the artifact does not bundle the SDK or a driver.

### Run development checks locally

Use Linux with Rust 1.94.0 as the active toolchain, Cargo, Python 3 and a C
compiler (`cc`). A CANN SDK, Ascend driver, NPU, Docker daemon and cluster
credentials are not required for these checks. Install the Rust formatting and
lint components, then run:

```sh
rustup component add rustfmt clippy
cargo fmt --all -- --check
bash scripts/ci.sh
python3 scripts/ci/check-doc-links.py
```

Formatting checks the root workspace's three production crates and does not need
Linux or the SDK. The CPU script needs no SDK/driver link stubs and runs
`cargo clippy --workspace --all-targets --locked -- -D warnings` for the root
workspace, including its test targets. The standalone CPU test workspaces are
run separately below; they are not included in `--workspace`.

The CPU script builds in a temporary directory and removes it on exit. It never
replaces an installed library. Preload tests start ordinary commands without
CANN, verify signal handlers and thread counts, and exercise missing-symbol
retry with global/local backends. Other integration runners supply their own
fake SDKs. These CPU artifacts have not passed real-SDK release verification.

| Check | Coverage |
| --- | --- |
| `cargo fmt --all -- --check` | Rust formatting for the root workspace's three production crates. |
| Workspace `cargo clippy` and `cargo test` | Clippy across all three Rust crates and all their targets with warnings denied; configuration defaults, bounds and migration errors; atomic overdraft pool behavior. |
| `test/manager_cpu` | Production manager arithmetic, fixed rest calculation, report aggregation and spatial exclusion from time rotation. The unused process scan is a panic-on-call test double. |
| `test/memory_cpu` | Production memory scan/quota paths, rollback, shared-memory ABI and bounded fork cleanup. Procfs reads and CANN calls use explicit test doubles; Linux futexes are real. |
| `test/memory_ledger` | Production per-card reservation ownership, interrupted allocation cleanup, failed frees, client lifetime, independent domains and overflow. CANN calls are mocked. |
| `test/worker_cpu/run.py` | Source-linked worker and hook admission cases with observed lock/futex boundaries; SDK timing-failure injection and recovery, multi-stream untimed drain, failed-drain termination, live-manager startup and stale-limit rejection; Cached/configured/DVPP/physical allocation admission, failure rollback, allocation/free alias deduplication, physical retain lifetimes, concurrent free/address reuse, per-card ownership, threads and fork. Each case runs in a separate process with a timeout. |
| `test/preload/run.py` | No eager SDK dependencies; ordinary shell/tool startup without CANN, preserved signal handlers, no preload-time supervisor, passive hooks, successful retry after global/local `dlopen`, and cached calls surviving the application's `dlclose`. |
| `test/memory_info/run.py` | Actual preloaded hook with a fake runtime: pool-specific capacities, native errors and output validation, quota clamping, physical-card remapping, unlimited/unconfigured calls, and cold spatial queries. |
| `test/dcmi_helper.sh` | Actual helper/interceptor with a fake DCMI driver: physical card/chip selection, errors, deadlines, descendant reaping, helper bypass, legacy rejection, SHM aliases and relative paths after chdir. |
| `test/process_local.sh` | Actual per-process cache, concurrent initialization and real fork cases. |
| `test/spatial_cpu/run.py` | Actual built Rust hook library preloaded into a C client with fake ACL: ceil budgets, resets, API failures, device/context switching and fork handling. |
| `test/host_args.sh` | HostArgs ABI, capture, admission, nested delegation, per-card routing, threads/fork, and cached launch calls after the application releases its ACL handle. |
| `test/scheduler_recovery.py` | Two actual preloaded processes with a fake runtime and opposing wall-clock jumps. Checks that the live lease survives clock skew, then kills the manager and checks takeover and HBM reclamation. |
| Documentation links | Local Markdown link destinations in the root READMEs and `docs/`; no external requests or rendered-anchor checks. |

The [workflow](../.github/workflows/ci.yml) runs on pull requests, pushes to `main`
and manual dispatch. A dedicated job checks formatting with Rust 1.94.0 and
`rustfmt`. CPU jobs run Clippy and regressions on native x86-64 and ARM64 Ubuntu
24.04 runners, separate from the release jobs. It uses a read-only repository
token and does not retain checkout credentials. Repository settings can require a maintainer to
approve the first workflow run from a fork.

### Hardware validation

Release CI establishes compilation and dynamic linkage against the recorded SDK;
CPU checks establish software behavior against controlled backends. Neither
establishes the minimum supported CANN version, hardware resource enforcement,
operator coverage, scheduling fairness, HBM accuracy on a device, or throughput.
The CANN 8.5.2 build version alone is not a claim of spatial hardware validation on
that runtime.

Before releasing a core change, validate the deployment in the intended
CANN/driver environment, check the selected physical device and effective core
budgets, run allocation and cleanup checks, and measure the actual workload after
warmup. Test each selected policy and resource configuration; keep those results
separate from CI. The historical [spatial validation](spatial-policy.md) records
its own hardware and workload scope.

For torch_npu, run `python3 test/memory_info/torch_hbm.py` on an idle NPU in a
container with the plugin's `/etc/ld.so.preload` mount, a 10 GiB HBM quota and
the default allocator. With `LD_PRELOAD` unset, the drop in reported free memory
must match the allocator's reservation and reverse after `empty_cache()`.

## 中文

### 构建发布库

[发布构建任务](../.github/workflows/ci.yml) 分别使用真实 CANN runtime 和 DCMI 库完整编译
Rust 工作区，与本地构建共用 [Dockerfile](../dockerfiles/Dockerfile) 和
[Make 入口](../Makefile)，采用与
[HAMi-core](https://github.com/Project-HAMi/HAMi-core/blob/main/.github/workflows/build-src.yml)
相同的容器构建方式。

准备 Git、Make、Docker 和 Docker Buildx，在仓库根目录执行：

```sh
make build-in-docker
cd dist && sha256sum -c SHA256SUMS
```

官方镜像支持 Linux AMD64 和 ARM64，Make 默认选择当前主机架构。显式选择目标并
分别保存两种架构的产物：

```sh
make build-in-docker PLATFORM=linux/amd64 OUT_DIR=dist/amd64
make build-in-docker PLATFORM=linux/arm64 OUT_DIR=dist/arm64
```

建议使用目标架构的原生构建器，跨架构构建需先配置 Docker Buildx 模拟。构建需要
联网获取 SDK 镜像及工具链，无需 NPU、驱动内核模块、集群凭据或仓库 secrets。

构建环境固定使用官方 `quay.io/ascend/cann:8.5.2-910b-ubuntu22.04-py3.11`
镜像的不可变摘要、CANN **8.5.2**、Ubuntu 22.04、HDK 驱动用户态库 **25.5.1** 和
Rust **1.94.0**，完整镜像地址及摘要见上方构建输入表。Rust 依赖通过 `Cargo.lock`
和 `--locked` 固定。即使镜像标签变化，摘要仍确定同一多架构 SDK 镜像索引，
Docker 根据目标架构选择对应镜像。

Dockerfile 下载匹配目标架构的官方 HDK 包，并核对其中固定的各架构 SHA256，
通过 `--noexec` 只提取用户态库，
不安装内核驱动；官方配套表包含 CANN 8.5.2 与 HDK 25.5.x，镜像源码、下载地址及
配套表链接见英文部分。构建使用 `/usr/local/Ascend/cann-8.5.2/lib64` 下的真实
runtime 库，以及 `/usr/local/Ascend/driver/lib64/driver` 下的 DCMI 库和依赖，
产物检查会核对真实 SDK 导出，并拒绝 `libvnpu.so` 的 CANN/runtime/DCMI 硬依赖。这里的驱动版本只说明构建时的用户态库；宿主机驱动
应与业务 CANN 和硬件配套。通过 `make build-in-docker OUT_DIR=out` 可修改导出目录。

导出产物包括：

| 文件 | 用途 |
| --- | --- |
| `dist/libvnpu.so` | 可部署到兼容业务容器、与所选目标架构一致的 release 库。 |
| `dist/vnpu-dcmi` | 配套的 DCMI 隔离查询可执行文件，与库一起安装。 |
| `dist/build-info.json` | 源码提交、Rust/Cargo 版本、SDK 镜像、CANN 版本信息、SDK 库哈希、ELF 依赖、hook 导出和 SDK API 可用性。 |
| `dist/SHA256SUMS` | 库、helper 和构建信息的校验和。 |

导出前，[产物检查脚本](../scripts/ci/verify-release.py) 核对 ELF 架构与共享库类型、
hook 与 SDK 导出符号，以及 `ldd -r` 是否能解析系统依赖；CANN/runtime/DCMI
按需解析，不能出现在 `DT_NEEDED` 中，
要求并记录 CANN 提供空分所需 API，因为空分已是默认策略。
`build-info.json` 还会列出 SDK 中缺失的可选 Graph 和异步计时 API。
这些检查不会初始化 CANN/DCMI 或执行 NPU 算子。

CI 分别在原生运行器构建：

| 目标架构 | 运行器 | 上传产物 |
| --- | --- | --- |
| Linux AMD64（`x86_64`） | `ubuntu-24.04` | `libvnpu-cann8.5.2-amd64` |
| Linux ARM64（`aarch64`） | `ubuntu-24.04-arm` | `libvnpu-cann8.5.2-arm64` |

每个 artifact 都包含上述四个文件，容器内部仍为 Ubuntu 22.04。业务容器需提供
架构匹配的系统库以及兼容的 CANN 和驱动库；产物不包含 SDK 或驱动。

### 本地运行开发检查

在 Linux 上将 Rust 1.94.0 设为当前工具链，准备 Cargo、Python 3 和 C 编译器
（`cc`），安装格式和静态检查组件后运行：

```sh
rustup component add rustfmt clippy
cargo fmt --all -- --check
bash scripts/ci.sh
python3 scripts/ci/check-doc-links.py
```

这些检查无需 CANN SDK、Ascend 驱动、NPU、Docker 服务或集群凭据。
格式检查覆盖根工作区的三个生产 crate，不依赖 Linux 或 SDK。CPU 脚本无需 SDK/driver
链接桩，直接执行 `cargo clippy --workspace --all-targets --locked -- -D warnings`，
覆盖根工作区及其测试目标，警告作为错误。独立 CPU 测试工作区在后续步骤运行，
不属于这里的 `--workspace` 范围。

CPU 脚本在临时目录构建，退出时清理，不替换已安装的库。预加载测试在没有 CANN
时启动普通命令，核对信号处理器和线程数，并用 global/local 后端验证缺失符号的
重试。其他集成测试提供独立的 fake SDK。这些 CPU 构建产物未通过真实 SDK 发布校验。

- 格式检查：`cargo fmt --all -- --check` 检查根工作区的三个生产 crate。
- 工作区 Clippy 和单元测试：对三个 crate 的所有目标运行 Clippy，将警告视为错误；
  验证配置默认值、范围、旧变量迁移错误，以及 overdraft 原子票池。
- Manager：实际源码的份额计算、fixed 休息时间、报告聚合、spatial 不参与时间轮转。
- Memory：内存扫描、配额、回滚、共享内存 ABI、带超时的 fork 清理；procfs 和 CANN 使用
  明确的测试替身，Linux futex 使用真实实现。
- Memory ledger：每卡预留账本、分配中途退出回收、释放失败、客户端生命周期、独立设备域和溢出；CANN 接口为模拟实现。
- Worker：源码链接的准入与 hook 路径，观测锁和 futex 边界；覆盖 Cached/配置/DVPP/物理分配的准入、失败回滚、分配及释放转调去重、物理句柄 retain 生命周期、并发释放时地址复用、每卡归属、线程及 fork。每个用例独立进程并限制超时。
- Preload：无 SDK 硬依赖、无 CANN 的普通命令启动、保留信号处理器、加载期无 supervisor、
  未配置时透传、global/local `dlopen` 后的符号重试，以及应用 `dlclose` 后缓存调用仍有效。
- Process-local：真实缓存实现的并发初始化和 fork。
- Memory info：预加载实际 Hook，使用 fake runtime 验证按池查询、原生错误及输出检查、配额上限、物理卡映射、不限额/未配置透传，以及空分初始化前的显存查询。
- Spatial：预加载实际构建的 Rust 库，通过 fake ACL 验证向上取整、重置、API 错误、
  设备/上下文切换及 fork 行为。
- HostArgs：ABI、capture、准入、嵌套转调、按卡路由、线程/fork，以及应用释放 ACL 句柄后的缓存调用。
- DCMI helper：使用 fake DCMI 驱动运行实际 helper/拦截库，覆盖物理卡/芯片选择、错误、超时、子孙进程回收、helper 旁路、旧协议拒绝、SHM 别名，以及 chdir 后的相对路径。
- Scheduler recovery：两个实际预加载进程使用 fake runtime 并分别向前和向后跳变墙钟，
  验证 manager 租约稳定，随后用 SIGKILL 验证接管和显存回收。
- 文档：检查根目录 README 与 `docs/` 的本地 Markdown 链接目标；不访问外部链接，
  不检查渲染后的锚点。

[CI 工作流](../.github/workflows/ci.yml) 在 PR、`main` 推送和手动触发时执行。
独立格式任务使用 Rust 1.94.0 和 `rustfmt`；CPU 任务在原生 x86-64 与 ARM64
Ubuntu 24.04 运行器上执行 Clippy 和回归，与发布构建任务分开。
Token 仅有仓库读取权限，不保留 checkout 凭据；fork 的首次运行可能需要维护者
按仓库设置批准。

### 真机验证

发布 CI 验证记录 SDK 下的完整编译与动态链接；CPU 测试验证受控后端下的软件逻辑。
二者均不能确定最低支持的 CANN 版本，也不代表硬件限额生效、算子覆盖率、调度
公平性、设备 HBM 统计准确度或吞吐结果。仅使用 CANN 8.5.2 构建，不代表已在该版本
运行时完成空分真机验证。

Core 发布前，应在目标 CANN/驱动环境核对实际选卡和核心预算，验证分配与清理，
并在完整预热后测量业务负载。验证所选策略和资源配置，将结果与 CI 分开记录。
[已有空分验证](spatial-policy.md) 单独说明了其硬件与负载范围。

验证 torch_npu 时，在空闲单卡容器内沿用插件挂载的 `/etc/ld.so.preload`，配置 10 GiB 显存配额，
使用默认分配器并保持 `LD_PRELOAD` 未设置。运行 `python3 test/memory_info/torch_hbm.py`，
检查可用显存减少量与分配器实际预留量一致，且 `empty_cache()` 后恢复。

部署配套产物前，请参阅[调度升级与真机验证](scheduler-upgrade.md)。

### 协议 7 真机验收

时分策略控制 Hook 准入。全局看门狗可以回收调度权，已获准但尚未返回的 native
调用，以及已提交给设备的 kernel，仍可能跨过调度权交接。POSIX 注册表锁在进程退出
时由内核释放。如果进程停在锁内（例如 `SIGSTOP`），单纯等待心跳超时无法解锁。
显存上限按 Hook 账本判断，DCMI 是诊断快照，聚合显存计数也允许短暂滞后。

在隔离的昇腾节点部署同一次构建的 `libvnpu.so` 和 `vnpu-dcmi`，记录卡型、
宿主驱动、容器 CANN、业务框架、物理卡 ID、镜像和库的摘要。用同卡同负载的原版数据
作为性能基线。先运行现有 [DCMI smoke](scheduler-upgrade.md)，再完成下列实机实验。

| 验收范围 | 实机步骤与应保存的结果 |
| --- | --- |
| 协议升级与设备插件 | 协调停机后用新文件启动，验证协议 6 的残留状态被拒绝，并确认回滚也使用独立状态。对照 Pod 视角、设备插件和核心日志，核对每个物理卡的额度、PID、已用显存和就绪状态。 |
| manager 接管 | 在 IDLE、RUNNING、MEASURING 分别终止 manager，验证存活 worker 恢复推进、代次增加、旧 manager 恢复执行时不能覆盖继任者状态。模拟单进程组没有继任者，记录退出时延。测量中暂停 native launch，确认超时样本未进入均值，并记录驱动上已提交算子的行为。 |
| 显存记账 | 同卡两个 Pod 并发申请到配额，逐项对照普通、Cached、DVPP、物理分配及 retain/free 的返回码、Hook 账本和 DCMI 快照。覆盖失败回滚、进程在设备调用中途退出、跨卡释放和逻辑卡交换。记录原生缓存与只走驱动路径造成的账本差异。 |
| 时分算力 | 在不同份额混跑 dynamic、fixed、overdraft，执行单流、多流、长 kernel、图捕获和回放。记录准入进度、实际设备时间、公平性以及吞吐和 P95/P99 延迟。用不同负载强度核对固定策略的 run/rest 比例和 overdraft 的借用上限。 |
| 空分及 SDK/驱动矩阵 | 在各目标卡型、CANN 和驱动组合上核对 Cube/Vector 限制及算子覆盖。测单任务和多任务的有效吞吐、并发与尾延迟。覆盖 device/context 重置、跨卡 stream 和目标业务（例如 vLLM Ascend）的冷启动、显存 profiling、预热、请求和长稳。 |
