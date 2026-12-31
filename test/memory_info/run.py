#!/usr/bin/env python3
"""Verify native memory queries and allocation accounting through Linux preloading.

CANN and per-card accounting state are controlled fixtures; no NPU is required.
"""
import argparse
import os
from pathlib import Path
import platform
import shutil
import struct
import subprocess
import tempfile


def probe_hbm_used(work):
    first_slot_hbm_used = 1088
    return struct.unpack_from("=Q", (work / "local.device-7").read_bytes(), first_slot_hbm_used)[0]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("library", type=Path)
    parser.add_argument("--case", action="append", default=[], help="Run only this named case, repeatable")
    args = parser.parse_args()
    if platform.system() != "Linux":
        parser.error("the preload probe requires Linux")
    library = args.library.resolve(strict=True)
    remaining = set(args.case)
    source = Path(__file__).resolve().parent
    mib = 1024 * 1024
    with tempfile.TemporaryDirectory(prefix="vnpu-memory-info-") as directory:
        root = Path(directory)
        subprocess.run(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC",
                        str(source / "runtime.c"), "-o", str(root / "libruntime.so")], check=True, timeout=60)
        shutil.copyfile(root / "libruntime.so", root / "libascendcl.so")
        subprocess.run(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror",
                        str(source / "probe.c"), "-L" + str(root), "-lruntime", "-ldl",
                        "-o", str(root / "probe")], check=True, timeout=60)
        clean = {k: v for k, v in os.environ.items()
                 if not k.startswith(("NPU_", "FAKE_"))
                 and k not in {"LD_PRELOAD", "LD_AUDIT", "LD_LIBRARY_PATH"}}
        failures = []
        count = 0

        def case(name, kind, free, total, result=0, settings=None, configured=True,
                 device_queries=1, null_output=0, fatal_used=None):
            nonlocal count
            if args.case and name not in remaining:
                return
            remaining.discard(name)
            work = root / name
            work.mkdir()
            env = dict(clean, LD_PRELOAD=str(library), LD_LIBRARY_PATH=str(root))
            if configured:
                env.update(NPU_GLOBAL_SHM_PATH=str(work / "global"),
                           NPU_LOCAL_SHM_PATH=str(work / "local"),
                           NPU_MEMORY_LIMIT_MB="4096", NPU_SCHED_POLICY="dynamic")
            env.update(settings or {})
            run = subprocess.run([str(root / "probe"), str(kind), str(result), str(free),
                                  str(total), str(device_queries), str(null_output)],
                                 env=env, text=True, capture_output=True, timeout=15)
            count += 1
            if fatal_used is not None:
                used = probe_hbm_used(work)
                releases = [line for line in run.stderr.splitlines() if line.startswith("fake aclrtFree ")]
                if (run.returncode != 78 or "cannot release over-quota allocation" not in run.stderr
                        or releases != ["fake aclrtFree address=0x200000000 count=1 rc=123"]
                        or used != fatal_used):
                    failures.append((name, run.returncode, run.stderr, used))
                    return
            elif run.returncode:
                failures.append((name, run.returncode, run.stderr))
                return
            print("PASS " + name, flush=True)

        case("aggregate-quota", 1, 2944 * mib, 4096 * mib)
        case("nonaggregate-pool-over-quota", 2, 2944 * mib, 4096 * mib)
        case("ddr-pool", 0, 1024 * mib, 2048 * mib)
        case("huge-page-pool", 4, 256 * mib, 512 * mib)
        case("exhausted-normal-pool", 5, 0, 256 * mib)
        case("empty-p2p-pool", 8, 0, 0)
        case("additional-native-type", 12, 32 * mib, 64 * mib)
        case("invalid-type-error", 99, 333, 444, result=107001, device_queries=0)
        case("unsupported-feature-error", 10, 333, 444, result=207000, device_queries=0)
        case("null-free-error", 1, 111, 222, result=101, null_output=1, device_queries=0)
        case("null-total-error", 1, 111, 222, result=101, null_output=2, device_queries=0)
        case("physical-card-remapping", 1, 1920 * mib, 4096 * mib, settings={"FAKE_DEVICE": "1"})
        case("exhausted-quota", 1, 0, 4096 * mib, settings={"FAKE_USED_MB": "4096"})
        case("small-quota-overhead", 1, 0, 64 * mib,
             settings={"NPU_MEMORY_LIMIT_MB": "64", "FAKE_USED_MB": "0"})
        case("unlimited", 1, 6144 * mib, 8192 * mib, settings={"NPU_MEMORY_LIMIT_MB": "0"})
        case("unlimited-cold-query", 1, 6144 * mib, 8192 * mib,
             settings={"NPU_MEMORY_LIMIT_MB": "0", "FAKE_COLD_QUERY": "1"})
        case("unconfigured", 1, 6144 * mib, 8192 * mib, configured=False, device_queries=0)
        case("no-current-device", 1, 6144 * mib, 8192 * mib, settings={"FAKE_NO_DEVICE": "1"})
        case("unmapped-current-device", 1, 6144 * mib, 8192 * mib, settings={"FAKE_DEVICE": "2"})
        case("spatial-cold-query", 1, 2944 * mib, 4096 * mib, settings={"NPU_SCHED_POLICY": "spatial"})
        case("acl-aggregate-quota", 1, 2944 * mib, 4096 * mib, settings={"FAKE_ACL_QUERY": "1"})
        case("acl-native-query-error", 99, 333, 444, result=107001, device_queries=0,
             settings={"FAKE_ACL_QUERY": "1"})
        case("acl-no-current-device", 1, 6144 * mib, 8192 * mib,
             settings={"FAKE_ACL_QUERY": "1", "FAKE_NO_DEVICE": "1"})
        case("acl-unmapped-current-device", 1, 6144 * mib, 8192 * mib,
             settings={"FAKE_ACL_QUERY": "1", "FAKE_DEVICE": "2"})
        case("acl-unconfigured-query", 1, 6144 * mib, 8192 * mib, configured=False, device_queries=0,
             settings={"FAKE_ACL_QUERY": "1"})
        for mode, settings in (("runtime", {}), ("acl-linked", {"FAKE_ACL_QUERY": "linked"}),
                               ("acl-handle", {"FAKE_ACL_QUERY": "handle"})):
            case(mode + "-query-selects-device", 1, 1920 * mib, 4096 * mib,
                 settings={**settings, "FAKE_QUERY_SELECT_DEVICE": "1"})
            case(mode + "-query-leaves-unmapped-device", 1, 6144 * mib, 8192 * mib,
                 settings={**settings, "FAKE_QUERY_SELECT_DEVICE": "2"})
            case(mode + "-query-native-error-with-unmapped-device", 99, 333, 444,
                 result=107001, device_queries=0, settings={**settings, "FAKE_DEVICE": "2"})
        case("acl-allocation-ledger", 1, 0, 0, settings={"FAKE_TEST_ALLOCATIONS": "1", "FAKE_USED_MB": "0"})
        for mode in ("rts", "pages", "shared", "dvpp", "sync-free", "physical-free"):
            name = "runtime-" + mode
            case(name, 1, 0, 0, settings={"FAKE_TEST_ALLOCATIONS": name, "FAKE_USED_MB": "0"})
        for mode in ("pages", "shared-pages", "shared-delegation", "shared-span", "shared-gap", "no-padding",
                     "delegated-scratch", "delegated-scratch-quota", "delegated-padding-boundary"):
            case("acl-" + mode, 1, 0, 0, settings={"FAKE_TEST_ALLOCATIONS": mode, "FAKE_USED_MB": "0"})
        case("acl-delegated-outer-failure", 1, 0, 0,
             settings={"FAKE_TEST_ALLOCATIONS": "delegated-scratch", "FAKE_OUTER_FAILURE": "1", "FAKE_USED_MB": "0"})
        case("acl-delegated-rollback-retry", 1, 0, 0,
             settings={"FAKE_TEST_ALLOCATIONS": "delegated-rollback-retry",
                       "NPU_MEMORY_LIMIT_MB": "2", "FAKE_USED_MB": "0"})
        for order in ("linked-first", "handle-first", "rollback-first"):
            case("acl-" + order, 1, 0, 0, settings={"FAKE_ACL_HANDLE": order, "FAKE_USED_MB": "0"})
        case("acl-rollback-fail", 1, 0, 0,
             settings={"FAKE_ACL_HANDLE": "rollback-fail", "FAKE_USED_MB": "0", "FAKE_FREE_MARKER": "1"},
             fatal_used=4096 * mib)
        if remaining:
            parser.error("unknown cases: " + ", ".join(sorted(remaining)))
        if failures:
            raise AssertionError(f"{len(failures)}/{count} memory cases failed: {failures}")
        print(f"PASS: {count} native memory cases; fake runtime, no NPU validation")


if __name__ == "__main__":
    main()
