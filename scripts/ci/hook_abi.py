#!/usr/bin/env python3
"""Check the preload ABI against the hooks required by the supported CANN paths."""

import argparse
from pathlib import Path
import subprocess


# This is the consumer contract. Deriving it from the library's definitions
# would let a missing hook pass. Some CANN versions bypass the legacy exports.
RUNTIME_HOOKS = {
    "rtAicpuKernelLaunchExWithArgs", "rtAicpuKernelLaunchWithFlag",
    "rtKernelLaunchWithFlagV2", "rtKernelLaunchWithHandleV2", "rtModelExecute",
    "rtMalloc", "rtMallocCached", "rtMemAlloc", "rtsMalloc", "rtMallocPhysical",
    "rtFreePhysical", "rtsMemMallocPhysical", "rtsMemFreePhysical",
    "rtFree", "rtsFree", "rtFreeWithDevSync", "rtMemGetInfoEx",
    "rtDvppMalloc", "rtDvppMallocWithFlag", "rtDvppFree", "rtMemRetainAllocationHandle",
    "rtSetDevice", "rtCtxSetCurrent", "rtStreamCreate", "rtStreamCreateWithFlags",
    "rtStreamCreateWithConfig", "rtStreamDestroy", "rtStreamDestroyForce",
    "rtCtxCreate", "rtCtxDestroy", "rtDeviceReset", "rtDeviceResetEx",
    "rtDeviceResetWithoutTsd", "rtDeviceResetForce",
}
ACL_MEMORY_HOOKS = {
    "aclrtMalloc", "aclrtMallocAlign32", "aclrtMallocCached", "aclrtMallocWithCfg",
    "aclrtMallocForTaskScheduler", "aclrtMallocPhysical", "aclrtFree", "aclrtFreeWithDevSync",
    "aclrtFreePhysical", "aclrtMemRetainAllocationHandle", "aclrtGetMemInfo",
}
ACL_SPATIAL_HOOKS = {
    "aclrtSetDevice", "aclrtSetCurrentContext", "aclrtResetDevice",
    "aclrtResetDeviceForce", "aclrtSetDeviceResLimit", "aclrtResetDeviceResLimit",
    "aclrtSetStreamResLimit", "aclrtResetStreamResLimit",
    "aclrtCreateStream", "aclrtCreateStreamWithConfig", "aclrtCreateStreamV2", "aclrtDestroyStream",
    "aclrtDestroyStreamForce", "aclrtCreateContext", "aclrtDestroyContext",
}
GRAPH_HOOKS = {
    "aclmdlRIExecute", "aclmdlRIExecuteAsync",
    "aclmdlRICaptureTaskUpdateBegin", "aclmdlRICaptureTaskUpdateEnd",
    "rtsStreamBeginTaskUpdate", "rtsStreamEndTaskUpdate",
}
HOOK_GROUPS = (
    (RUNTIME_HOOKS, "restore the runtime hook in crates/hook/src"),
    (ACL_MEMORY_HOOKS, "declare ACL memory hooks with acl_hooks! in crates/hook/src/memory_acl.rs"),
    (ACL_SPATIAL_HOOKS | GRAPH_HOOKS, "restore the hook in crates/hook/src/hook.rs"),
    ({"aclrtLaunchKernelWithHostArgs"}, "restore the hook in crates/hook/src/host_args.rs"),
    ({"dlsym"}, "restore the hook in crates/hook/src/dlsym.rs"),
)


def exports(path, env=None):
    command = ["readelf", "--dyn-syms", "--wide", str(path)]
    result = subprocess.run(command, capture_output=True, text=True, env=env)
    if result.returncode:
        raise ValueError(f"{' '.join(command)} failed:\n{result.stderr}")
    return {
        fields[7].split("@", 1)[0]
        for line in result.stdout.splitlines()
        if len(fields := line.split()) >= 8 and fields[4] in {"GLOBAL", "WEAK"}
        and fields[5] in {"DEFAULT", "PROTECTED"} and fields[6] != "UND"
    }


def require_hook_exports(path, env=None):
    actual = exports(path, env)
    errors = []
    expected = set()
    for names, fix in HOOK_GROUPS:
        expected.update(names)
        if missing := names - actual:
            errors.append(f"{', '.join(sorted(missing))}: {fix}")
    if errors:
        raise ValueError(f"{path} lacks required preload exports:\n" + "\n".join(errors))
    return expected


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("library", type=Path)
    args = parser.parse_args()
    try:
        hooks = require_hook_exports(args.library)
    except (OSError, ValueError) as error:
        parser.exit(1, f"{error}\n")
    print(f"PASS: {len(hooks)} required preload exports")


if __name__ == "__main__":
    main()
