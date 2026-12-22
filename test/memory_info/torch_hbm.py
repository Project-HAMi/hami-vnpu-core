"""Check torch_npu accounting in an isolated container with a finite HBM quota."""

import os

import torch
import torch_npu


MIB = 1 << 20


def sample(quota):
    torch.npu.synchronize()
    free, total = torch.npu.mem_get_info()
    assert total == quota, (total, quota)
    return free, torch.npu.memory_reserved()


def main():
    quota = int(os.environ["NPU_MEMORY_LIMIT_MB"]) * MIB
    torch.npu.set_device(0)
    torch.npu.empty_cache()
    before, baseline = sample(quota)
    tensor = torch.empty(512 * MIB, dtype=torch.uint8, device="npu:0")
    live, reserved = sample(quota)
    delta = reserved - baseline
    assert delta >= tensor.nbytes, delta
    assert before - live == delta, (before, live, delta)
    del tensor
    torch.npu.empty_cache()
    after, released = sample(quota)
    assert (after, released) == (before, baseline), (before, after, baseline, released)
    print(f"PASS torch_npu reserved and released {delta / MIB:g} MiB")


if __name__ == "__main__":
    main()
