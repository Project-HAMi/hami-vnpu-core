# HostArgs compute admission regression

Run on Linux with Rust and a C compiler:

```sh
bash test/host_args.sh
```

The fixture builds the actual interceptor against fake CANN libraries. It checks
the public CANN `aclrtLaunchKernelWithHostArgs` ABI (eight arguments, including
64-bit sizes, and a negative `aclError`), then reads the real worker's shared
token counter. It exercises ACL loaded with both `RTLD_GLOBAL` and `RTLD_LOCAL`.
It selects the dynamic policy explicitly and preinitializes independent local
domains for physical cards 0 and 1 (`NPU_LOCAL_SHM_PATH.device-<id>`). A live parent reserves the manager
slot so the real supervisor cannot replace the fixture's controlled token state.

- Eager calls consume one token and wait when no token is available.
- Switching cards with default or unrecorded streams charges only the current
  card. Concurrent threads on two cards retain independent token balances.
- Capture records no execution, leaves the token balance unchanged, and does not
  initialize a worker, even when the provider delegates to legacy hooks.
- A failed capture-status query still takes the admission path.
- Delegation through all five existing compute hooks and recursive HostArgs
  calls consume one token for the outer operation; errors restore that scope.
- Synchronous and asynchronous replays preserve native errors and consume one
  token even when CANN delegates to `rtModelExecute`.
- A mixed batch waits for the replay stream to change from pending (1) to
  complete (0) before publishing its report.
- A finite synchronous timeout includes admission time. Expired waits skip
  dispatch and leave the token balance unchanged.
- Four concurrent callers and a fork inside the provider do not share an
  admission bypass incorrectly.

To test a prebuilt interceptor (including a deployment branch with other fixes):

```sh
HAMI_ARTIFACT_DIR=/path/to/release bash test/host_args.sh
```

This fixture verifies interception and accounting, not NPU execution. On Ascend,
also compare distinct long embedding inputs (full eager prefill) with repeated
inputs (prefix-cache hits that may replay captured graphs). Check real token
consumption as well as successful responses. Repeated identical long prompts
alone do not establish coverage of the eager path.
