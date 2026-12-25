# 配置说明

[English](configuration.md) · [策略选择](scheduling-policies.zh-CN.md)

本文对应本分支的库。每个参与控制的应用进程都应加载匹配的 `libvnpu.so`，并在启动前配置环境变量。修改环境变量不会升级旧版库二进制。

## 资源与协同配置

| 环境变量 | 默认值 | 取值与含义 |
| --- | --- | --- |
| `NPU_GLOBAL_SHM_PATH` | 受控工作负载必填 | 位于可读写、宿主机共享目录中的非空文件路径。需要在同一设备上进行时分协调的工作负载应访问同一个底层注册表文件。库会创建文件，无须手动创建或调整大小。`spatial` 的 manager 配置也需要该变量。 |
| `NPU_LOCAL_SHM_PATH` | `/tmp/vnpu_local_shmem` | 由应用进程组成的一个记账/调度组的非空文件路径。组内参与进程须访问同一个底层文件；独立组使用不同文件。 |
| `NPU_MEMORY_LIMIT_MB` | `0` | 非负整数。虽然名称为 `_MB`，实际单位为 MiB，`1` 对应 `1,048,576` 字节。`0` 关闭 HBM 配额。转换为 `u64` 字节数时会溢出的值被拒绝。 |
| `NPU_COMPUTE_LIMIT` | `1` | `1`～`100` 的整数。`dynamic`/`overdraft` 中为相对份额，`fixed` 中为运行/休息目标百分比，`spatial` 中为每进程的核组预算百分比。空分也接受 `groups:N`，以正整数指定精确核组数。参见[整卡配额](spatial-policy.md#planning-a-full-card)。 |
| `NPU_SCHED_POLICY` | `spatial` | 仅接受 `dynamic`、`fixed`、`overdraft`、`spatial`。去除首尾空白，core 的策略名区分大小写。详见[策略利弊](scheduling-policies.zh-CN.md)。 |

同一组环境变量分别作用于每张选中的物理卡。`NPU_MEMORY_LIMIT_MB=20480` 表示**每张卡各有 20 GiB**，由组内使用该卡的进程共享；卡 A 的用量不占用卡 B 的额度。不需要逐卡配置列表。每张卡的时分调度状态和令牌也独立。`spatial` 算力预算分别作用于每个进程/设备；增加 worker 进程不会在进程之间平分该预算。

准备好可写共享目录并安装匹配的库后，可这样启动：

```bash
export NPU_GLOBAL_SHM_PATH=/hami-shared-region/registry
export NPU_LOCAL_SHM_PATH=/tmp/vnpu-local
export NPU_MEMORY_LIMIT_MB=20480
export NPU_COMPUTE_LIMIT=30
export NPU_SCHED_POLICY=spatial
LD_PRELOAD=/opt/hami/libvnpu.so python3 your_model.py
```

应用通过 CANN 选择设备或 Context。两个路径都是**基础路径**，库会追加 `.device-<物理卡 ID>`，单卡也采用此规则。例如使用物理卡 6、7 时，会创建 `/tmp/vnpu-local.device-6` 和 `/tmp/vnpu-local.device-7`，各有 20 GiB 配额。库通过 CANN 将逻辑序号映射到物理卡，因此不同进程的可见设备顺序不同也不会记错卡。同卡竞争的时分负载应使用同一全局基础路径；独立记账组使用不同本地基础路径。


## 共享内存与进程生命周期

每张物理卡首次进入被拦截的 NPU 路径时，库为该卡延迟启动 supervisor。共享本地 SHM 的进程选出进程内 manager，无须另起 manager 程序。宿主进程至少运行三秒后才参加选举；worker 最多等待十秒，等待本地 SHM 完成初始化。

共享本地文件的进程必须采用相同策略、配额、全局注册表路径和 PID namespace，且能互相读取 `/proc/<pid>/stat`。本地文件校验策略和配额，包括算力配置的单位。组跨越容器等隔离边界时，部署需提供共享文件和共享 PID namespace。

升级库、切换策略或配置时，先停止所有使用该本地文件的进程，再使用全新的本地 SHM 文件启动。参与进程仍在映射文件时，不要截断、删除或重建 SHM。追加字段保留了监控偏移，不代表新旧进程映射可以混用。打开全局注册表时会等待文件至少达到当前布局大小，随后 supervisor 在注册表事务内校验 `REGISTRY_PROTOCOL`。不兼容的调度协议会使进程以状态码 `78` 退出。请遵循[调度升级流程](scheduler-upgrade.md)，只有全部使用者停止后才能替换注册表。

资源配置非法、无法确定当前物理卡或无法初始化必要的每卡 limiter 时，进程以状态码 `78` 退出。空分资源设置或读回校验失败也以 `78` 退出。

HBM 准入包含未完成的分配预留，分配失败时退回预留。切卡后释放已拦截的分配，仍扣减原属卡的用量。ACL 与 runtime 之间的同一笔分配只计一次，配置原样交给 CANN 校验。

ACL 虚拟显存分配按芯片和接口要求加入填充，再按 `aclrtPointerGetAttributes` 返回的设备页大小向上取整。直接调用 `rtMalloc`、`rtMallocCached`、`rtMemAlloc` 和 `rtsMalloc` 时，按 `rtPointerGetAttributes` 返回的设备页大小向上取整，不额外添加 ACL 填充。查不到属性时按申请量记账。对于 4 KiB 设备页，同一进程在同一卡上共用的 [2 MiB 驱动映射](https://gitcode.com/cann/driver/blob/e0bb8840578352e51b89630ad0f417c74670bc1e/src/ascend_hal/svm/v2/devmm/devmm_virt_com_heap.h#L21) 只计一次，最后一块释放后退账。库在分配后复查配额，超额时释放本次分配并返回 `207001`。检查前驱动用量可能短暂超出配额。

记账对象是当前容器本地记账组创建的分配。导出、导入或映射已有分配不会新增费用；从容器外导入的显存不计费。通过 `rtFree`、`rtsFree`、`rtFreeWithDevSync`、`rtFreePhysical` 或 `rtsMemFreePhysical` 成功释放时，按原分配记录退账。释放失败保留费用；并发释放期间地址被复用，也不会删除新分配的记录。

通过 `rtMemAlloc`、`rtsMalloc`、`rtDvppMalloc` 和 `rtDvppMallocWithFlag` 分配的显存，若 runtime 将指针标为 DVPP，则按每次 runtime 申请量向上取整到 4 KiB。驱动可能为内存池额外预留显存。物理分配通过 `rtMallocPhysical` 或 `rtsMemMallocPhysical` 拦截；显式指定目标卡时，记到该卡。对已跟踪的物理句柄执行 retain，只增加引用数，不重复计费。最后一个引用成功释放，且在途生命周期操作完成后，才退回原费用。Managed/UVM 和驱动共享池/Buffer 记账不在本次支持范围内。

每卡域的 DCMI 快照仅用于诊断，不覆盖这份记账。限额覆盖被拦截的分配，并非驱动归属到进程的全部物理 HBM。Runtime/Context 开销及绕过 Hook 的分配路径可能使驱动用量更高。每张卡上的不同 Context 使用各自的计时 stream/event。每卡域有 32 个由 Context 共享的计时/报告槽位和 64 个进程记账槽位；空分 worker 不占计时槽位。刚销毁的 Context 已完成的报告可能保留到当前批次消费完毕。

SHM 字段偏移保持不变，但文件名现在表示物理卡域。监控程序须读取带后缀的文件，每个文件中的 `hbm_used[0]` 表示该卡用量。升级时停止旧参与进程并使用新的基础路径；旧的无后缀文件不会与此版本协调。


显式 Stream 资源修改按记录的归属卡处理。Kernel 提交仍遵守 CANN 的要求：Stream 所属 Context 必须是当前 Context，请先切换再提交。设备重置会使已跟踪的 Stream 归属失效；重新选择设备/Context 后重新创建 Stream。

## 高级调度与日志

除非针对具体时分工作负载做测量，建议保留调度参数默认值。这些参数影响时分策略，不改变空分核心预算。

| 环境变量 | 默认值 | 作用与解析方式 |
| --- | --- | --- |
| `NPU_TOKEN_SCALE` | `100.0` | admission 批次大小及 `fixed` 休息时长的浮点倍率。解析后的值最小为 `0.1`；数值无法解析或非有限时回退为 `1.0`，与未设置时的默认值不同。使用有限正数。 |
| `NPU_AVG_ALPHA` | `0.7` | 更新平均 kernel 时长时，新测量值的浮点权重；值越大响应越快。解析失败或非有限值回退为 `0.7`；解析后的值限制在 `0.05`～`0.95`。使用有限数值。 |
| `RUST_LOG` | `info` | `env_logger` 日志过滤器，例如 `RUST_LOG=limiter=debug,hook=debug`。空分初始化及致命错误也会直接写入 stderr。 |
| `RUST_LOG_STYLE` | `auto` | `env_logger` 颜色样式：`auto`、`always`、`never`。不影响直接写入 stderr 的诊断。 |

`overdraft` 的内部默认值为 10 个共享 admission ticket、每次 admission 调用累计阻塞 5,000 µs 后允许借用、1,000 µs 轮询。这些参数没有环境变量。已经打开的池耗尽后可在同一轮内再次补充；10 表示池容量，不表示每轮累计上限或运行时长预算。通过 `NPU_SCHED_POLICY=overdraft` 启用。

显存查询保留 CANN 对请求类型和内存池的映射，以及原生错误码。启用配额时，报告总量取原生池总量与配额的较小值；报告空闲量取原生池空闲量与“配额减去已拥有的分配预留及 128 MiB 开销”的较小值，配额余额不足时为零。空池仍返回零。无法获取有效的当前逻辑设备时，查询返回原生值，不应用配额上限。同卡的所有查询使用同一份组内账本，不按页类型拆分配额。128 MiB 是内部常量，已配置的配额仍是分配上限；查询显存不会应用空分算力预算。

## 库加载与构建路径

| 环境变量 | 生效范围 | 含义 |
| --- | --- | --- |
| `LD_PRELOAD` | 应用的 Linux 动态加载器 | 容器专用 `/etc/ld.so.preload` 文件的可选替代方式；指定 `libvnpu.so` 的绝对路径，例如 `/opt/hami/libvnpu.so`。 |
| `LD_LIBRARY_PATH` | 应用/构建加载器 | Linux 通用依赖搜索路径。需能找到匹配的 CANN runtime 和 Ascend driver 库；它是加载器配置，不是配额控制。 |
| `ASCEND_TOOLKIT_HOME` | 发布产物校验 | Toolkit 根目录，默认 `/usr/local/Ascend/ascend-toolkit/latest`；校验读取 `<root>/lib64`。 |
| `ASCEND_DRIVER_HOME` | 发布产物校验 | Driver 根目录，默认 `/usr/local/Ascend/driver`；校验读取 `<root>/lib64/driver`。 |

库不在链接时依赖 CANN runtime/DCMI，只在实际使用时解析 SDK 符号，也支持通过 `RTLD_LOCAL` 加载的 SDK；可选符号缺失后，后续 `dlopen` 成功可再次查找。未配置资源时，预加载保持被动、runtime hook 透传；显式资源配置仍要求有效的 manager 配置。

在使用 glibc 的 Linux（AArch64 和 x86-64）上，配置资源后，直接链接的 AscendCL 显存调用和通过 `libascendcl.so` 句柄调用 `dlsym` 获取的显存接口共用同一份账本。两条路径分别保留函数指针，以兼容 CANN 提供的不同实现。支持带版本号的库文件名，只接管当前 SDK 中实际存在的显存接口。其他库、`RTLD_DEFAULT` 和 `RTLD_NEXT` 保留原有查找范围。

在业务容器内挂载专用的 `/etc/ld.so.preload` 文件，内容为库的绝对路径，即可让子进程继承注入，无需修改框架启动命令。挂载范围仅限业务容器。启动 NPU 应用前仍需准备兼容的 CANN/driver 库及其搜索路径。上述两个校验目录变量不会安装依赖或设置应用运行时搜索路径。

## 旧变量迁移

默认调度策略已改为 `spatial`，`NPU_COMPUTE_LIMIT` 默认值仍为 `1`。此前通过不设置
策略来使用 Dynamic 的部署，应显式设置 `NPU_SCHED_POLICY=dynamic` 以保留原有行为。
所有策略都仍须配置 `NPU_GLOBAL_SHM_PATH`。

必须完全删除旧变量；即使设为空字符串，或同时存在新变量，当前解析器仍会拒绝其存在。

| 已移除变量 | 替代配置 |
| --- | --- |
| `NPU_MEM_QUOTA` | `NPU_MEMORY_LIMIT_MB`，单位 MiB |
| `NPU_PRIORITY` | `NPU_COMPUTE_LIMIT`，`1`～`100` 的整数 |
| `NPU_FIXED_SHARE_RATIO` | 原 fixed-share 行为使用 `NPU_SCHED_POLICY=fixed`；相对共享使用 `dynamic` |
| `NPU_OVERDRAFT_ENABLED` | `NPU_SCHED_POLICY=overdraft` |

库不会读取 `NPU_LOCAL_SHM_NAME`。应通过 `NPU_LOCAL_SHM_PATH` 指定文件路径，
选择本地记账组；只设置名称不会覆盖默认的 `/tmp/vnpu_local_shmem`。

实现来源：[资源解析](../crates/limiter/src/config.rs)、[manager 参数](../crates/limiter/src/manager.rs)、[supervisor](../crates/limiter/src/supervisor.rs)、[worker 与 HBM 记账](../crates/limiter/src/worker.rs)、[日志](../crates/limiter/src/supervisor.rs)、[懒加载](../crates/limiter/src/dynamic.rs)。

替换已有库时应成对安装 helper，并执行[调度升级流程](scheduler-upgrade.md)。`NPU_DCMI_HELPER_PATH` 可指定可执行文件，默认使用 `libvnpu.so` 同目录的 `vnpu-dcmi`；相对路径以库加载时的工作目录为基准。本地与全局路径必须指向不同文件，包括符号链接和硬链接别名。
