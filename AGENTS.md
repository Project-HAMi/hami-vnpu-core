# Repository invariants

| Rule | Enforcement |
| --- | --- |
| Retain every supported preload entry point, including SDK variants that can dispatch directly. Update the ABI contract when support changes. | `python3 scripts/ci/hook_abi.py <libvnpu.so>` checks the built ELF in CPU CI. Release verification uses the same contract. |
| Route memory-info hooks through `memory::query_hbm`. Preserve native errors and outputs when a card cannot be resolved. | `SchedulerClient::hbm_quota_info` returns bounds without access to C output pointers. `python3 test/memory_info/run.py <libvnpu.so>` covers the runtime, linked ACL and explicit ACL query paths in CPU CI. |
| When testing direct and delegated allocation paths, verify which native entry points ran as well as the quota balance. | The memory preload probe checks the fake runtime's call counts for the RTS, synchronized free and physical-memory variants in CPU CI. |
