//! Coordinate admissions across ACL and legacy runtime calls.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::AtomicPtr;
use std::thread::LocalKey;
use std::time::{Duration, Instant};

use limiter::externed_api::RT_ERROR_NONE;
use limiter::worker::LaunchKind;

const ACL_ERROR_RT_WAIT_TIMEOUT: i32 = 107019;

thread_local! {
    // A fork child checks its PID before reusing the enclosing native scope.
    static ACL_LAUNCH_PID: Cell<u32> = const { Cell::new(0) };
    static ACL_SUBMISSION: Cell<Option<(u64, LaunchKind)>> = const { Cell::new(None) };
    static TASK_UPDATE_PID: Cell<u32> = const { Cell::new(0) };
}

struct NativeScope {
    active_pid: &'static LocalKey<Cell<u32>>,
    previous: u32,
    outermost: bool,
}

impl NativeScope {
    fn enter(active_pid: &'static LocalKey<Cell<u32>>) -> Self {
        let pid = std::process::id();
        let previous = active_pid.with(|active| active.replace(pid));
        Self {
            active_pid,
            previous,
            outermost: previous != pid,
        }
    }
}

impl Drop for NativeScope {
    fn drop(&mut self) {
        self.active_pid.with(|active| active.set(self.previous));
    }
}

fn record_delegated_launch(stream: u64, kind: LaunchKind) {
    if matches!(kind, LaunchKind::Replay)
        && matches!(ACL_SUBMISSION.get(), Some((outer, _)) if outer == stream)
    {
        ACL_SUBMISSION.set(Some((stream, kind)));
    }
}

/// An ACL implementation may delegate to a legacy hook with the outer ticket still active.
pub(crate) fn submit_legacy_launch(
    stream: u64,
    kind: LaunchKind,
    submit: impl FnOnce() -> u64,
) -> u64 {
    let active = ACL_LAUNCH_PID.with(Cell::get);
    if active != 0 && active == std::process::id() {
        let result = submit();
        if result == RT_ERROR_NONE {
            record_delegated_launch(stream, kind);
        }
        return result;
    }
    let ticket =
        crate::npu_limiter().wait_for_stream_token(|| crate::ownership::stream_identity(stream));
    let result = submit();
    ticket.complete_as(result == RT_ERROR_NONE, kind);
    result
}

pub(crate) fn submit_acl_launch(
    stream: u64,
    kind: LaunchKind,
    should_admit: impl FnOnce() -> bool,
    submit: impl FnOnce() -> i32,
) -> i32 {
    let scope = NativeScope::enter(&ACL_LAUNCH_PID);
    let admission = (scope.outermost && should_admit()).then(|| {
        let ticket = crate::npu_limiter()
            .wait_for_stream_token(|| crate::ownership::stream_identity(stream));
        let previous = ACL_SUBMISSION.replace(Some((stream, kind)));
        (ticket, previous)
    });
    let result = submit();
    if let Some((ticket, previous)) = admission {
        let (_, submitted) = ACL_SUBMISSION.replace(previous).unwrap_or((stream, kind));
        ticket.complete_as(result == 0, submitted);
    } else if !scope.outermost && result == 0 {
        record_delegated_launch(stream, kind);
    }
    result
}

/// A positive CANN timeout covers both admission and synchronous execution.
pub(crate) fn submit_sync_model(timeout: i32, submit: impl FnOnce(i32) -> i32) -> i32 {
    let scope = NativeScope::enter(&ACL_LAUNCH_PID);
    if !scope.outermost {
        return submit(timeout);
    }
    let deadline = (timeout > 0).then(|| Instant::now() + Duration::from_millis(timeout as u64));
    let client = crate::npu_limiter();
    if !client.is_time_sliced() {
        return submit(timeout);
    }
    let Some(ticket) = client.wait_for_sync_token(deadline) else {
        return ACL_ERROR_RT_WAIT_TIMEOUT;
    };
    let remaining = deadline.map_or(timeout, |end| {
        end.saturating_duration_since(Instant::now())
            .as_nanos()
            .div_ceil(1_000_000) as i32
    });
    if deadline.is_some() && remaining == 0 {
        ticket.cancel();
        return ACL_ERROR_RT_WAIT_TIMEOUT;
    }
    let result = submit(remaining);
    ticket.complete(result == 0);
    result
}

pub(crate) fn submit_graph_update(stream: u64, start: bool, update: impl FnOnce() -> i32) -> i32 {
    let scope = NativeScope::enter(&TASK_UPDATE_PID);
    if scope.outermost {
        crate::npu_limiter().graph_task_update(
            || crate::ownership::stream_identity(stream),
            start,
            update,
        )
    } else {
        update()
    }
}

type HostArgsFn = unsafe extern "C" fn(
    *mut c_void,
    u32,
    *mut c_void,
    *mut c_void,
    *mut c_void,
    usize,
    *mut c_void,
    usize,
) -> i32;

fn real() -> HostArgsFn {
    static REAL: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    let symbol = limiter::dynamic::resolve_sdk_symbol(&REAL, c"aclrtLaunchKernelWithHostArgs")
        .expect("cannot resolve CANN aclrtLaunchKernelWithHostArgs");
    assert!(
        symbol != aclrtLaunchKernelWithHostArgs as *const () as *mut c_void,
        "cannot resolve CANN aclrtLaunchKernelWithHostArgs"
    );
    unsafe { std::mem::transmute(symbol) }
}

// CANN acl_rt.h ABI: aclError is a signed C int; argument sizes/counts are size_t.
// Opaque pointers are forwarded without inspecting their pointed-to layouts.
#[allow(non_snake_case)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn aclrtLaunchKernelWithHostArgs(
    func_handle: *mut c_void,
    num_blocks: u32,
    stream: *mut c_void,
    config: *mut c_void,
    host_args: *mut c_void,
    args_size: usize,
    placeholders: *mut c_void,
    placeholder_count: usize,
) -> i32 {
    let real = real();
    submit_acl_launch(
        stream as u64,
        LaunchKind::Kernel,
        || should_admit_host_args(stream as u64),
        || unsafe {
            real(
                func_handle,
                num_blocks,
                stream,
                config,
                host_args,
                args_size,
                placeholders,
                placeholder_count,
            )
        },
    )
}

/// Captured work is charged on replay and a failed status query keeps eager admission active.
fn should_admit_host_args(stream: u64) -> bool {
    let mut capture_status = 0;
    let mut model = 0;
    let result = unsafe {
        limiter::externed_api::rtStreamGetCaptureInfo(stream, &mut capture_status, &mut model)
    };
    result != 0 || capture_status == 0
}
