#!/usr/bin/env python3
"""Exercise real preload, manager takeover and ledger recovery with a fake runtime."""

import ctypes
import os
from pathlib import Path
import select
import struct
import subprocess
import sys
import tempfile
import time


RUNTIME = r"""
#define _GNU_SOURCE
#include <stdatomic.h>
#include <stdint.h>
#include <time.h>
#include <sys/syscall.h>
#include <unistd.h>

static _Atomic int wall_offset;
void set_wall_offset(int offset) { atomic_store(&wall_offset, offset); }

int clock_gettime(clockid_t clock, struct timespec *ts) {
    int rc = syscall(SYS_clock_gettime, clock, ts);
    if (rc == 0 && clock == CLOCK_REALTIME)
        ts->tv_sec += atomic_load(&wall_offset);
    return rc;
}

int rtGetDevice(int *id) { *id = 0; return 0; }
int rtGetDevicePhyIdByIndex(unsigned id, unsigned *physical) {
    *physical = id;
    return 0;
}
uint64_t rtMalloc(uint64_t *ptr, uint64_t size, unsigned type, unsigned short module) {
    *ptr = 0x1234;
    return 0;
}
"""


MIB = 1024 * 1024


def actor(runtime, size):
    libc_scope = ctypes.CDLL(None)
    fake = ctypes.CDLL(runtime)
    malloc = libc_scope.rtMalloc
    malloc.argtypes = (ctypes.POINTER(ctypes.c_uint64), ctypes.c_uint64,
                       ctypes.c_uint32, ctypes.c_uint16)
    malloc.restype = ctypes.c_uint64
    pointer = ctypes.c_uint64()
    assert malloc(ctypes.byref(pointer), size, 0, 0) == 0
    assert pointer.value == 0x1234
    print("ready", flush=True)
    for line in sys.stdin:
        fake.set_wall_offset(int(line))
        print(int(time.time()), flush=True)


def reply(child):
    assert select.select([child.stdout], [], [], 8)[0], "actor did not answer"
    return child.stdout.readline().strip()


def jump(child, days):
    child.stdin.write(f"{days * 86400}\n")
    child.stdin.flush()
    return int(reply(child))


def read_local(root):
    region = (root / "local.device-0").read_bytes()
    owner, generation, heartbeat, _, ready = struct.unpack_from("<iIQiI", region, 6200)
    used = {}
    for i in range(64):
        offset = 1080 + i * 80
        pid = struct.unpack_from("<i", region, offset)[0]
        if pid > 0:
            used[pid] = struct.unpack_from("<Q", region, offset + 8)[0]
    return owner, generation, heartbeat, ready, used


def until(check, seconds):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if check():
            return
        time.sleep(0.02)
    raise AssertionError("timed out waiting for scheduler recovery")


def integration(artifacts):
    with tempfile.TemporaryDirectory(prefix="vnpu-scheduler-recovery-") as directory:
        root = Path(directory)
        source = root / "runtime.c"
        runtime = root / "libruntime.so"
        source.write_text(RUNTIME)
        subprocess.run(["cc", "-shared", "-fPIC", str(source), "-o", str(runtime)], check=True)
        env = os.environ.copy()
        env.update(
            LD_PRELOAD=f"{artifacts / 'libvnpu.so'}:{runtime}",
            LD_LIBRARY_PATH=str(root),
            NPU_GLOBAL_SHM_PATH=str(root / "global"),
            NPU_LOCAL_SHM_PATH=str(root / "local"),
            NPU_DCMI_HELPER_PATH=str(root / "disabled-helper"),
            NPU_SCHED_POLICY="dynamic",
            NPU_COMPUTE_LIMIT="30",
            NPU_MEMORY_LIMIT_MB="16",
        )
        env.pop("NPU_DCMI_HELPER_PROCESS", None)
        children = []

        def start(size):
            child = subprocess.Popen(
                [sys.executable, __file__, "--actor", str(runtime), str(size)],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, env=env,
            )
            children.append(child)
            assert reply(child) == "ready"
            return child

        try:
            first, second = start(2 * MIB), start(3 * MIB)
            owner, generation, heartbeat, ready, used = read_local(root)
            assert owner == first.pid and generation and ready == 1
            assert used == {first.pid: 2 * MIB, second.pid: 3 * MIB}
            assert abs(jump(first, 7) - time.time() - 7 * 86400) < 4
            assert abs(jump(second, -7) - time.time() + 7 * 86400) < 4

            # Keep both contenders running beyond the manager takeover timeout.
            # Their wall clocks disagree, but the incumbent lease stays live.
            time.sleep(3.2)
            current = read_local(root)
            assert current[0:2] == (first.pid, generation)
            assert 0 < current[2] - heartbeat
            assert abs(time.monotonic() * 1_000_000 - current[2]) < 1_000_000

            first.kill()
            first.wait(timeout=5)

            def recovered():
                pid, epoch, _, ready, charges = read_local(root)
                return (pid == second.pid and epoch > generation and ready == 1
                        and charges == {second.pid: 3 * MIB})

            until(recovered, 7)
        finally:
            for child in children:
                if child.poll() is None:
                    child.kill()
                child.wait(timeout=5)
    print("PASS: real preload, opposing wall-clock jumps, SIGKILL takeover and HBM reaping")


if __name__ == "__main__":
    if sys.argv[1] == "--actor":
        actor(sys.argv[2], int(sys.argv[3]))
    else:
        integration(Path(sys.argv[1]).resolve())
