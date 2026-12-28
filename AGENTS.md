# Repository invariants

| Rule | Enforcement |
| --- | --- |
| Retain every supported preload entry point, including SDK variants that can dispatch directly. Update the ABI contract when support changes. | `python3 scripts/ci/hook_abi.py <libvnpu.so>` checks the built ELF in CPU CI. Release verification uses the same contract. |
