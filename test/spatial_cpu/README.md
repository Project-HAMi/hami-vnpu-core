# Spatial policy CPU integration tests

```sh
cargo build --release --locked -p hook
python3 test/spatial_cpu/run.py target/release/libvnpu.so
```

Run on Linux in the normal CANN build environment. The runner preloads the actual
built Rust library into a C client linked to a fake ACL backend. No device or
compute workload is used. Existing runtime/DCMI link dependencies must be
resolvable. The fake backend and all test processes are temporary and bounded.

Cases cover rounding whole Cube/Vector groups up across percentage boundaries,
including 20% = 7 Cube / 14 Vector on a 32/64 device and 1% = 1 Cube / 2 Vector
on a 20/40 device. Exact `groups:6`, `groups:10`, and `groups:16` values on a
32/64 device cover full-card planning, readback, and resource resets.
Cases also cover other ratios and a device with one group.
Upward rounding is always accepted; invalid percentages and zero physical resource
counts still fail. Cases also cover original error returns, optional API absence,
readback failures, the default spatial budget when the policy is unset, required
configuration and APIs for that default, pass-through for explicitly selected
time-sliced policies, stream/device resets,
reference-counted nonfinal reset, distinct physical counts on two devices,
concurrent repeated initialization, and fork before/during/after initialization.
An explicit stream resource override after selecting multiple devices is refused
because CANN 9.1 exposes no general public stream-to-device query. These tests
verify hooks and configuration; they do not establish hardware enforcement or
custom-kernel coverage.
