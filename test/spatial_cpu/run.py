#!/usr/bin/env python3
"""Exercise the actual built Rust libvnpu.so against a fake ACL, with no NPU.

Usage: python3 test/spatial_cpu/run.py target/release/libvnpu.so
No CANN runtime or DCMI library is required; calls resolve from the fake backend.
"""
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile


def main():
    if platform.system() != "Linux":
        raise RuntimeError("Linux is required for the LD_PRELOAD integration tests")
    if len(sys.argv) != 2:
        raise SystemExit("Usage: run.py /absolute/path/to/libvnpu.so")
    library = Path(sys.argv[1]).resolve(strict=True)
    source = Path(__file__).resolve().parent
    results = []
    with tempfile.TemporaryDirectory(prefix="hami-spatial-cpu-") as directory:
        work = Path(directory)
        backends = {}
        for variant, flags in [("full", []), ("missing-get", ["-DOMIT_GET"]),
                               ("missing-set", ["-DOMIT_SET"]),
                               ("missing-stream-get", ["-DOMIT_STREAM_GET"]),
                               ("acl-primary-state", ["-DOMIT_RUNTIME_PRIMARY_STATE"]),
                               ("runtime-primary-state", ["-DOMIT_ACL_PRIMARY_STATE"]),
                               ("missing-primary-state", ["-DOMIT_RUNTIME_PRIMARY_STATE", "-DOMIT_ACL_PRIMARY_STATE"]),
                               ("missing-primary-handle", ["-DOMIT_PRIMARY_HANDLE"])]:
            target = work / variant
            target.mkdir()
            subprocess.run(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC",
                            "-Wl,-soname,libfake_acl.so", *flags, str(source / "fake_acl.c"),
                            "-o", str(target / "libfake_acl.so")], check=True)
            backends[variant] = target
        executable = work / "client"
        # Select exactly one backend through each case's LD_LIBRARY_PATH below.
        # An embedded old-style DT_RPATH can override it and silently load the
        # full backend in missing-API cases on older Linux linker toolchains.
        subprocess.run(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", str(source / "client.c"),
                        "-L" + str(backends["full"]), "-lfake_acl", "-pthread",
                        "-o", str(executable)], check=True)

        def case(name, compute_limit="33", mode="initial", expected=None, code=0,
                 policy="spatial", backend="full", settings=None, error=None):
            env = {key: value for key, value in os.environ.items()
                   if not key.startswith("FAKE_") and key not in {
                       "NPU_MEMORY_LIMIT_MB", "NPU_COMPUTE_LIMIT", "NPU_SCHED_POLICY",
                       "NPU_LOCAL_SHM_PATH",
                       "NPU_MEM_QUOTA", "NPU_PRIORITY", "NPU_FIXED_SHARE_RATIO", "NPU_OVERDRAFT_ENABLED"}}
            env.update(LD_PRELOAD=str(library),
                       LD_LIBRARY_PATH=str(backends[backend]) + ":" + env.get("LD_LIBRARY_PATH", ""),
                       NPU_GLOBAL_SHM_PATH=str(work / (name + "-global")),
                       NPU_LOCAL_SHM_PATH=str(work / (name + "-local")))
            if compute_limit is not None:
                env["NPU_COMPUTE_LIMIT"] = str(compute_limit)
            if policy is not None:
                env["NPU_SCHED_POLICY"] = policy
            for key, value in (settings or {}).items():
                if value is None:
                    env.pop(key, None)
                else:
                    env[key] = value
            run = subprocess.run([str(executable), mode], env=env, capture_output=True,
                                 text=True, timeout=20)
            assert run.returncode == code, (name, run.returncode, run.stdout, run.stderr)
            if expected is not None:
                assert run.stdout.splitlines() == expected, (name, run.stdout, run.stderr)
            if code == 78:
                assert "fatal" in run.stderr, (name, run.stderr)
            if error:
                assert error in run.stderr, (name, run.stderr)
            if policy in {None, "spatial"} and code == 0 and mode not in {"fork-after", "fork-locked"}:
                rounding = "exact" if str(compute_limit).strip().startswith("groups:") else "ceil"
                assert f"rounding={rounding} cooperative=1" in run.stderr, (name, run.stderr)
            results.append(dict(name=name, passed=True, returncode=run.returncode))
            print("PASS " + name, flush=True)

        case("paired-950dt-at-twenty-percent", compute_limit="20",
             settings={"FAKE_CUBE": "32", "FAKE_VECTOR": "64"}, expected=["7 14"])
        exact_950dt = {"FAKE_CUBE": "32", "FAKE_VECTOR": "64"}
        case("exact-950dt-clamp-and-reset", compute_limit="groups:6", mode="basic",
             settings=exact_950dt, expected=["6 12"] * 3 + ["stream=12"] + ["6 12"] * 2,
             error="requested_groups=6 cube=6/32 vector=12/64")
        case("exact-groups-with-default-policy", policy=None, compute_limit=" groups:6 ",
             settings=exact_950dt, expected=["6 12"])
        for groups, budget in [(10, "10 20"), (16, "16 32")]:
            case(f"exact-950dt-{groups}-groups", compute_limit=f"groups:{groups}",
                 settings=exact_950dt, expected=[budget])
        case("exact-groups-restored-after-device-resource-reset", mode="device-resource-reset",
             compute_limit="groups:6", settings=exact_950dt, expected=["6 12", "6 12"])
        case("exact-groups-restored-after-stream-resource-reset", mode="stream-reset",
             compute_limit="groups:6", settings=exact_950dt, expected=["stream=6/12"])
        case("exact-groups-preserve-each-device-ratio", compute_limit="groups:6", mode="multi-device",
             settings={**exact_950dt, "FAKE_CUBE1": "24", "FAKE_VECTOR1": "36"},
             expected=["6 12", "12 18", "6 12", "12 18"])
        case("exact-groups-refuse-over-capacity", code=78, compute_limit="groups:33",
             settings=exact_950dt,
             error="NPU_COMPUTE_LIMIT=groups:33 exceeds 32 available spatial core groups")
        for groups in ("", "0", "-1", "6.5"):
            case("exact-groups-refuse-" + (groups or "empty"), code=78,
                 compute_limit=f"groups:{groups}", error="requires a positive integer N")
        for percent, cube, vector in [("1", 1, 2), ("2", 1, 2), ("5", 1, 2),
                                       ("6", 2, 4), ("10", 2, 4), ("12", 3, 6),
                                       ("22", 5, 10), ("30", 6, 12), ("31", 7, 14),
                                       ("32", 7, 14), ("33", 7, 14), ("35", 7, 14),
                                       ("60", 12, 24), ("66", 14, 28), ("95", 19, 38),
                                       ("96", 20, 40), ("99", 20, 40), ("100", 20, 40)]:
            budget = f"{cube} {vector}"
            case("ceil-" + percent, compute_limit=percent, mode="basic",
                 expected=[budget] * 3 + [f"stream={vector}"] + [budget] * 2)
        for percent in ["", "0", "101", "-1", "10x"]:
            case("refuse-" + (percent or "empty"), compute_limit=percent, code=78)
        case("default-one-percent-ceil", compute_limit=None, expected=["1 2"])
        case("default-policy-applies-spatial", policy=None, mode="basic",
             expected=["7 14"] * 3 + ["stream=14"] + ["7 14"] * 2)
        case("default-policy-and-compute", policy=None, compute_limit=None, expected=["1 2"])
        case("default-policy-missing-global-path", policy=None,
             settings={"NPU_GLOBAL_SHM_PATH": None}, code=78, error="NPU_GLOBAL_SHM_PATH")
        for name, settings in [
                ("setter-failure", {"FAKE_FAIL_SET": "1"}),
                ("getter-failure", {"FAKE_FAIL_GET": "1"}),
                ("setter-ignored", {"FAKE_IGNORE_SET": "1"}),
                ("readback-mismatch", {"FAKE_BAD_READBACK": "1"}),
                ("zero-cube-count", {"FAKE_CUBE": "0"}),
                ("zero-vector-count", {"FAKE_VECTOR": "0"})]:
            case(name, settings=settings, code=78)
        case("paired-vector-smaller-than-cube", compute_limit="31",
             settings={"FAKE_CUBE": "40", "FAKE_VECTOR": "20"}, expected=["14 7"])
        case("paired-two-to-three", compute_limit="20",
             settings={"FAKE_CUBE": "24", "FAKE_VECTOR": "36"}, expected=["6 9"])
        case("single-group-when-counts-are-coprime", compute_limit="1",
             settings={"FAKE_CUBE": "7", "FAKE_VECTOR": "13"}, expected=["7 13"])
        case("maximum-count-arithmetic", compute_limit="100", settings={"FAKE_CUBE": "4294967295", "FAKE_VECTOR": "4294967295"},
             expected=["4294967295 4294967295"])
        for backend, symbol in [("missing-get", "aclrtGetDeviceResLimit"),
                                ("missing-set", "aclrtSetDeviceResLimit")]:
            case(backend, backend=backend, code=78, error=symbol)
            case("default-policy-" + backend, policy=None, backend=backend, code=78, error=symbol)
        for policy in ["dynamic", "fixed", "overdraft"]:
            case("passthrough-" + str(policy), policy=policy, backend="missing-get", mode="passthrough",
                 expected=["20 40", "20 40", "100 40", "stream=100", "20 40", "20 40", "gets=0"])
        case("context-initialization", mode="context", expected=["7 14"])
        case("resource-reset-reapplied", mode="device-resource-reset", expected=["7 14"] * 2)
        case("nonfinal-reset-does-not-rescale", mode="refcount-reset", expected=["7 14"] * 2)
        case("force-reset-does-not-rescale", mode="force-reset", expected=["7 14"])
        case("failed-reset-preserves-cap", mode="failed-reset", settings={"FAKE_FAIL_RESET": "1"}, expected=["7 14"])
        for api in ["acl", "runtime", "ex", "without-tsd"]:
            case(api + "-nonfinal-reset-keeps-stream-owner", mode="partial-stream-reset",
                 settings={"FAKE_RESET_API": api}, expected=["references=1", "stream=7/14"])
            case(api + "-final-reset-removes-primary-owner", mode="final-stream-reset",
                 settings={"FAKE_RESET_API": api}, code=78, error="untracked stream")
            case(api + "-failed-reset-keeps-stream-owner", mode="partial-stream-reset",
                 settings={"FAKE_RESET_API": api, "FAKE_FAIL_RESET": "1"},
                 expected=["references=2", "stream=7/14"])
        for api in ["acl-force", "force"]:
            case(api + "-reset-removes-primary-with-outstanding-reference", mode="partial-stream-reset",
                 settings={"FAKE_RESET_API": api}, code=78, error="untracked stream")
            case(api + "-reset-keeps-explicit-context-owner", mode="explicit-context-reset",
                 settings={"FAKE_RESET_API": api}, expected=["references=0", "stream=7/14"])
        for backend in ["acl-primary-state", "runtime-primary-state"]:
            case(backend + "-nonfinal-reset-keeps-owner", mode="partial-stream-reset", backend=backend,
                 expected=["references=1", "stream=7/14"])
            case(backend + "-final-reset-removes-owner", mode="final-stream-reset", backend=backend,
                 code=78, error="untracked stream")
        for name, backend, settings in [
                ("primary-state-missing", "missing-primary-state", {}),
                ("primary-state-failed", "full", {"FAKE_FAIL_PRIMARY_STATE": "1"}),
                ("primary-state-invalid", "full", {"FAKE_BAD_PRIMARY_STATE": "1"}),
                ("primary-handle-missing", "missing-primary-handle", {}),
                ("primary-handle-failed", "full", {"FAKE_FAIL_PRIMARY_HANDLE": "1"})]:
            case(name + "-preserves-nonfinal-reset", mode="partial-stream-reset", backend=backend,
                 settings=settings, expected=["references=1", "stream=7/14"])
        case("runtime-only-reset-needs-no-acl-query", mode="partial-stream-reset", policy="overdraft",
             backend="missing-primary-state", settings={"FAKE_RESET_API": "runtime"},
             expected=["references=1", "stream=100/100"])
        case("stream-override-clamped", mode="stream-set", expected=["stream=7/14"])
        case("stream-reset-reapplied", mode="stream-reset", expected=["stream=7/14"])
        for name, backend, settings in [
                ("stream-get-missing", "missing-stream-get", {}),
                ("stream-get-failed", "full", {"FAKE_FAIL_STREAM_GET": "1"}),
                ("stream-write-ignored", "full", {"FAKE_IGNORE_STREAM_SET": "1"})]:
            case(name, mode="stream-set", backend=backend, settings=settings, code=78,
                 error="aclrtGetStreamResLimit" if name == "stream-get-missing" else None)
        case("stream-write-failed-keeps-native-error", mode="stream-set",
             settings={"FAKE_FAIL_STREAM_SET": "1"}, code=2)
        case("stream-current-device-failure", mode="stream-set", settings={"FAKE_FAIL_CURRENT": "1"}, code=78)
        case("two-device-bases", mode="multi-device", settings={"FAKE_CUBE1": "40", "FAKE_VECTOR1": "80"},
             expected=["7 14", "14 28", "7 14", "14 28"])
        case("tracked-cross-device-streams", mode="multi-stream",
             settings={"FAKE_CUBE1": "40", "FAKE_VECTOR1": "80"},
             expected=["stream=7/14", "stream=14/28"])
        for object_type in ["stream", "context"]:
            case(object_type + "-destroy-completion-does-not-forget-reused-handle",
                 mode=object_type + "-destroy-reuse-race",
                 settings={"FAKE_CUBE1": "40", "FAKE_VECTOR1": "80",
                           "FAKE_" + object_type.upper() + "_DESTROY_RACE": "1"},
                 expected=["stream=14/28"])
        for mode in ["acl-stream-v2", "runtime-stream-config"]:
            case(mode + "-tracked", mode=mode, settings={"FAKE_CUBE1": "40", "FAKE_VECTOR1": "80"},
                 expected=["stream=14/28"])
        for variant in ["basic", "ex", "without-tsd", "force"]:
            case("runtime-reset-" + variant + "-removes-stream-owner", mode="runtime-reset-" + variant,
                 code=78, error="untracked stream")
            case("runtime-reset-" + variant + "-native-failure-keeps-owner", mode="runtime-reset-" + variant,
                 settings={"FAKE_FAIL_RESET": "1"}, expected=["stream=7/14"])
        case("runtime-reset-restores-budget-on-next-selection", mode="runtime-reset-reapply", expected=["7 14"])
        case("unknown-cross-device-stream-refused", mode="unknown-stream", code=78,
             error="untracked stream")
        case("multi-device-default-stream", mode="multi-default-stream",
             settings={"FAKE_CUBE1": "40", "FAKE_VECTOR1": "80"}, expected=["stream=14/28"])
        case("create-context-only-initialization", mode="create-context-only",
             settings={"FAKE_CUBE1": "40", "FAKE_VECTOR1": "80"}, expected=["14 28"])
        case("create-native-error-preserved", mode="create-error", settings={"FAKE_FAIL_CREATE": "1"}, expected=["7 14"])
        for api in ["acl", "runtime"]:
            case(api + "-stream-handle-reused-on-another-card", mode="lifecycle-" + api + "-reuse",
                 settings={"FAKE_CUBE1": "40", "FAKE_VECTOR1": "80"}, expected=["stream=14/28"])
            case(api + "-destroyed-stream-owner-removed", mode="lifecycle-" + api + "-destroy",
                 code=78, error="untracked stream")
            case(api + "-destroyed-context-streams-removed", mode="lifecycle-" + api + "-context-destroy",
                 code=78, error="untracked stream")
            case(api + "-force-reset-keeps-explicit-context-streams", mode="lifecycle-" + api + "-reset",
                 expected=["stream=7/14"])
            for object_type in ["stream", "context"]:
                case(api + "-failed-" + object_type + "-destroy-owner-retained",
                     mode="lifecycle-" + api + "-" + object_type + "-failed-destroy",
                     settings={"FAKE_FAIL_DESTROY": "1"}, expected=["stream=7/14"])
        for action in ["set", "reset"]:
            case("raw-switch-tracked-stream-" + action, mode="raw-switch-stream-" + action,
                 settings={"FAKE_CUBE1": "40", "FAKE_VECTOR1": "80"},
                 expected=["stream=20/14"] if action == "set" else ["stream=7/14"])
        case("concurrent-repeat-no-rescaling", mode="concurrent", expected=["7 14"])
        case("concurrent-distinct-card-stream-lifecycles", mode="concurrent-multi-device",
             settings={"FAKE_CUBE1": "40", "FAKE_VECTOR1": "80"}, expected=["7 14", "14 28"])
        case("fork-before-initialization", mode="fork-before", expected=["7 14", "child=0", "7 14"])
        case("fork-after-initialization-refused", mode="fork-after", expected=["child=78"])
        case("fork-inherited-lock-not-touched", mode="fork-locked", settings={"FAKE_SLOW_GET": "1"}, expected=["child=78"])
        case("fork-from-internal-set-callback-refused", mode="fork-callback",
             settings={"FAKE_FORK_IN_SET": "1"}, expected=["7 14", "child=78"])
        case("fork-from-internal-get-callback-refused", mode="fork-callback",
             settings={"FAKE_FORK_IN_GET": "1"}, expected=["7 14", "child=78"])
        case("direct-runtime-first-selection", mode="direct-runtime", code=97,
             settings={"FAKE_STOP_RUNTIME": "1"})
        case("direct-runtime-device-switch", mode="direct-runtime-switch", code=97,
             settings={"FAKE_STOP_RUNTIME": "1", "FAKE_CUBE1": "40", "FAKE_VECTOR1": "80",
                       "FAKE_EXPECT_CUBE": "14", "FAKE_EXPECT_VECTOR": "28"})
    print(json.dumps(dict(status="passed", library=str(library), cases=len(results),
                         no_npu=True, results=results), indent=2))


if __name__ == "__main__":
    main()
