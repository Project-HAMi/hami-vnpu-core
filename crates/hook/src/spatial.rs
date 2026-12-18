//! Cooperative CANN core budgets. These are not exclusive physical partitions.
//!
//! ACL declarations match acl_rt.h in CANN 9.1: aclError and the resource enum
//! are C ints, device IDs are int32_t, and contexts/streams are opaque pointers.
//! Cache physical counts separately from application state: a reference-counted
//! device reset need not restore the original resource counts.

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::{CStr, c_void};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};

use limiter::config::{ENV_COMPUTE_LIMIT, ManagerConfig, SchedPolicy};

const MAX_DEVICES: i32 = 256;
const CUBE: i32 = 0;
const VECTOR: i32 = 1;

#[derive(Default)]
struct Budget {
    physical: Option<[u32; 2]>,
    limit: [u32; 2],
    applied: bool,
}

#[derive(Clone, Copy)]
enum Request {
    Percent(u32),
    Groups(NonZeroU32),
}

struct Policy {
    request: Option<Request>,
    devices: Mutex<HashMap<i32, Budget>>,
}

static POLICY: crate::process::ProcessLocal<Policy> = crate::process::ProcessLocal::new();
// A child may obtain a new policy without touching inherited locks, but must not
// reuse the parent's initialized CANN context. Fork before device use is allowed.
static DEVICE_PROCESS: AtomicU32 = AtomicU32::new(0);
thread_local! { static INTERNAL: Cell<bool> = const { Cell::new(false) }; }

pub(crate) fn fatal(reason: &str) -> ! {
    eprintln!(
        "[hami-vnpu-core spatial] fatal pid={}: {reason}",
        std::process::id()
    );
    unsafe { libc::_exit(78) }
}

fn policy() -> &'static Policy {
    let pid = std::process::id();
    let policy = POLICY.get_or_init(pid, || {
        let spatial = limiter::config::vnpu_configuration_requested()
            && SchedPolicy::from_env().unwrap_or_else(|error| fatal(&error))
                == SchedPolicy::Spatial;
        let request = if spatial {
            let cfg = ManagerConfig::from_env().unwrap_or_else(|error| fatal(&error));
            Some(
                cfg.spatial_groups
                    .map_or(Request::Percent(cfg.compute_limit), Request::Groups),
            )
        } else {
            None
        };
        Policy {
            request,
            devices: Mutex::new(HashMap::new()),
        }
    });
    if policy.request.is_some() {
        let owner = DEVICE_PROCESS.load(Ordering::Acquire);
        if owner != 0 && owner != pid {
            fatal(
                "NPU use after fork is unsupported; exec a fresh process before using spatial policy",
            );
        }
    }
    policy
}

pub fn enabled() -> bool {
    policy().request.is_some()
}

pub(crate) fn internal() -> bool {
    // A CANN callback can fork on this very thread while InternalGuard is live.
    // Check the process before consulting inherited TLS; otherwise `true` would
    // bypass policy() and its PID guard in the child. Owner zero is the ordinary
    // non-spatial path and needs no getpid call here.
    let owner = DEVICE_PROCESS.load(Ordering::Acquire);
    if owner != 0 && owner != std::process::id() {
        fatal("NPU use after fork is unsupported; inherited internal callback");
    }
    INTERNAL.with(Cell::get)
}

struct InternalGuard(bool);
impl InternalGuard {
    fn enter() -> Self {
        Self(INTERNAL.with(|flag| flag.replace(true)))
    }
}
impl Drop for InternalGuard {
    fn drop(&mut self) {
        INTERNAL.with(|flag| flag.set(self.0));
    }
}

fn devices(policy: &Policy) -> MutexGuard<'_, HashMap<i32, Budget>> {
    policy
        .devices
        .lock()
        .unwrap_or_else(|_| fatal("resource bookkeeping lock is poisoned"))
}

pub(crate) fn mark_device_use() {
    let pid = std::process::id();
    let owner = DEVICE_PROCESS.load(Ordering::Acquire);
    if owner == 0 {
        // All participating threads have the same PID. Mark before a CANN call
        // so a fork during initialization also fails closed in the child.
        let _ = DEVICE_PROCESS.compare_exchange(0, pid, Ordering::AcqRel, Ordering::Acquire);
    } else if owner != pid {
        fatal("NPU use after fork is unsupported");
    }
}

unsafe fn symbol<T: Copy>(name: &CStr) -> T {
    unsafe { optional_symbol(name) }
        .unwrap_or_else(|| fatal(name.to_str().unwrap_or("missing CANN symbol")))
}

unsafe fn optional_symbol<T: Copy>(name: &CStr) -> Option<T> {
    let address = limiter::dynamic::sdk_symbol(name)?;
    // Each call site supplies the exact function-pointer type from acl_rt.h.
    assert_eq!(std::mem::size_of::<T>(), std::mem::size_of_val(&address));
    Some(unsafe { std::mem::transmute_copy(&address) })
}

type DeviceGet = unsafe extern "C" fn(i32, i32, *mut u32) -> i32;
type DeviceSet = unsafe extern "C" fn(i32, i32, u32) -> i32;
type StreamGet = unsafe extern "C" fn(*mut c_void, i32, *mut u32) -> i32;
type StreamSet = unsafe extern "C" fn(*mut c_void, i32, u32) -> i32;

fn current_device() -> i32 {
    static GET_DEVICE: std::sync::atomic::AtomicPtr<c_void> =
        std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());
    let address = limiter::dynamic::resolve_sdk_symbol(&GET_DEVICE, c"aclrtGetDevice")
        .unwrap_or_else(|| fatal("aclrtGetDevice"));
    let get: unsafe extern "C" fn(*mut i32) -> i32 = unsafe { std::mem::transmute(address) };
    let mut device = -1;
    if unsafe { get(&mut device) } != 0 {
        fatal("cannot obtain current device");
    }
    device
}

fn allocation([cube, vector]: [u32; 2], request: Request) -> [u32; 2] {
    if cube == 0 || vector == 0 {
        fatal("initial physical resource count is zero");
    }
    let (mut group_count, mut remainder) = (cube, vector);
    while remainder != 0 {
        (group_count, remainder) = (remainder, group_count % remainder);
    }
    let limit = match request {
        Request::Percent(percent) => {
            (u64::from(group_count) * u64::from(percent)).div_ceil(100) as u32
        }
        Request::Groups(groups) if groups.get() <= group_count => groups.get(),
        Request::Groups(groups) => fatal(&format!(
            "{ENV_COMPUTE_LIMIT}=groups:{groups} exceeds {group_count} available spatial core groups"
        )),
    };
    [cube / group_count * limit, vector / group_count * limit]
}

fn apply(map: &mut HashMap<i32, Budget>, device: i32, request: Request) {
    if !(0..MAX_DEVICES).contains(&device) {
        fatal("device ID is out of range");
    }
    let budget = map.entry(device).or_default();
    if budget.applied {
        return;
    }
    mark_device_use();
    let get: DeviceGet = unsafe { symbol(c"aclrtGetDeviceResLimit") };
    let set: DeviceSet = unsafe { symbol(c"aclrtSetDeviceResLimit") };
    if budget.physical.is_none() {
        let mut physical = [0; 2];
        for resource in CUBE..=VECTOR {
            if unsafe { get(device, resource, &mut physical[resource as usize]) } != 0 {
                fatal("cannot obtain initial device resource count");
            }
        }
        budget.limit = allocation(physical, request);
        budget.physical = Some(physical);
    }
    for resource in CUBE..=VECTOR {
        let cap = budget.limit[resource as usize];
        if unsafe { set(device, resource, cap) } != 0 {
            fatal("cannot set device resource limit");
        }
        let mut readback = 0;
        if unsafe { get(device, resource, &mut readback) } != 0 || readback != cap {
            fatal("device resource limit readback mismatch");
        }
    }
    budget.applied = true;
    let physical = budget.physical.unwrap();
    let (request_key, value, rounding) = match request {
        Request::Percent(percent) => ("requested", percent, "ceil"),
        Request::Groups(groups) => ("requested_groups", groups.get(), "exact"),
    };
    eprintln!(
        "[hami-vnpu-core spatial] pid={} device={device} {request_key}={value} cube={}/{} vector={}/{} rounding={rounding} cooperative=1",
        std::process::id(),
        budget.limit[0],
        physical[0],
        budget.limit[1],
        physical[1]
    );
}

/// Runtime entry can verify initialization if an application bypassed ACL device
/// selection. Applying after a custom operator has already tiled is unsupported.
pub fn ensure_current_device() {
    if internal() {
        return;
    }
    let policy = policy();
    let Some(request) = policy.request else {
        return;
    };
    let _internal = InternalGuard::enter();
    let mut map = devices(policy);
    apply(&mut map, current_device(), request);
}

/// Apply the configured budget after an API creates a context for this device.
pub(crate) fn ensure_device(device: i32) {
    if internal() {
        return;
    }
    let policy = policy();
    let Some(request) = policy.request else {
        return;
    };
    let _internal = InternalGuard::enter();
    apply(&mut devices(policy), device, request);
}

/// Runtime selection may create native internal streams before its context is
/// fully installed. Suppress lifecycle tracking for those implementation details.
pub(crate) fn runtime_selection(operation: impl FnOnce() -> i32) -> i32 {
    let nested = internal();
    if enabled() {
        mark_device_use();
    }
    let guard = InternalGuard::enter();
    let rc = operation();
    drop(guard);
    if rc == 0 && !nested {
        ensure_current_device();
    }
    rc
}

fn primary_snapshot(device: i32) -> Option<crate::ownership::ContextSnapshot> {
    type GetPrimary = unsafe extern "C" fn(i32, *mut *mut c_void) -> i32;
    let get: GetPrimary = unsafe { optional_symbol(c"rtGetPriCtxByDeviceId") }?;
    let mut context = std::ptr::null_mut();
    if unsafe { get(device, &mut context) } != 0 || context.is_null() {
        return None;
    }
    Some(crate::ownership::snapshot_context(context))
}

fn primary_inactive(device: i32) -> bool {
    type GetState = unsafe extern "C" fn(i32, *mut u32, *mut i32) -> i32;
    if let Some(get) = unsafe { optional_symbol::<GetState>(c"rtsGetPrimaryCtxState") } {
        let mut flags = 0;
        let mut active = -1;
        if unsafe { get(device, &mut flags, &mut active) } == 0 {
            return active == 0;
        }
    }
    // Only use an ACL API already loaded by the application. Runtime-only users
    // must not gain a libascendcl dependency just to release a reference.
    if let Some(get) = unsafe { optional_symbol::<GetState>(c"aclrtGetPrimaryCtxState") } {
        let mut active = -1;
        // acl_rt.h reserves flags and requires nullptr, unlike the runtime API.
        return unsafe { get(device, std::ptr::null_mut(), &mut active) } == 0 && active == 0;
    }
    false
}

/// A successful reference-counted reset need not destroy its primary context.
/// Observe native lifetime without consulting the possibly destroyed current
/// context or clearing unrelated explicitly created contexts on the same card.
pub(crate) fn runtime_reset(device: i32, force: bool, operation: impl FnOnce() -> i32) -> i32 {
    if internal() {
        return operation();
    }
    if enabled() {
        mark_device_use();
    }
    let guard = InternalGuard::enter();
    let measurement = crate::ownership::pause_device_measurement(device);
    let before = primary_snapshot(device);
    let rc = operation();
    if rc == 0
        && let Some(before) = before
        && (force || primary_inactive(device))
    {
        crate::ownership::retire_context_snapshot(before);
    }
    drop(measurement);
    drop(guard);
    if rc == 0 {
        let policy = policy();
        if policy.request.is_some()
            && let Some(budget) = devices(policy).get_mut(&device)
        {
            budget.applied = false;
        }
    }
    rc
}

pub fn set_device(device: i32) -> i32 {
    let real: unsafe extern "C" fn(i32) -> i32 = unsafe { symbol(c"aclrtSetDevice") };
    if internal() {
        return unsafe { real(device) };
    }
    if !enabled() {
        let _internal = InternalGuard::enter();
        return unsafe { real(device) };
    }
    let policy = policy();
    let _internal = InternalGuard::enter();
    let mut map = devices(policy);
    mark_device_use();
    let rc = unsafe { real(device) };
    if rc == 0 {
        apply(&mut map, device, policy.request.unwrap());
    }
    rc
}

/// # Safety
/// `context` must be a valid live CANN context handle.
pub unsafe fn set_context(context: *mut c_void) -> i32 {
    let real: unsafe extern "C" fn(*mut c_void) -> i32 =
        unsafe { symbol(c"aclrtSetCurrentContext") };
    if internal() {
        return unsafe { real(context) };
    }
    if !enabled() {
        let _internal = InternalGuard::enter();
        return unsafe { real(context) };
    }
    let policy = policy();
    let _internal = InternalGuard::enter();
    let mut map = devices(policy);
    mark_device_use();
    let rc = unsafe { real(context) };
    if rc == 0 {
        apply(&mut map, current_device(), policy.request.unwrap());
    }
    rc
}

pub fn reset_device(device: i32, force: bool) -> i32 {
    let real: unsafe extern "C" fn(i32) -> i32 = unsafe {
        symbol(if force {
            c"aclrtResetDeviceForce"
        } else {
            c"aclrtResetDevice"
        })
    };
    runtime_reset(device, force, || unsafe { real(device) })
}

pub fn set_device_resource(device: i32, resource: i32, value: u32) -> i32 {
    let real: DeviceSet = unsafe { symbol(c"aclrtSetDeviceResLimit") };
    if internal() || !enabled() || !(CUBE..=VECTOR).contains(&resource) {
        return unsafe { real(device, resource, value) };
    }
    let policy = policy();
    let _internal = InternalGuard::enter();
    let mut map = devices(policy);
    apply(&mut map, device, policy.request.unwrap());
    let cap = map[&device].limit[resource as usize];
    let rc = unsafe { real(device, resource, value.min(cap)) };
    if rc == 0 {
        let get: DeviceGet = unsafe { symbol(c"aclrtGetDeviceResLimit") };
        let mut readback = 0;
        if unsafe { get(device, resource, &mut readback) } != 0 || readback > cap {
            fatal("device override exceeds the resource budget");
        }
    }
    rc
}

pub fn reset_device_resources(device: i32) -> i32 {
    let real: unsafe extern "C" fn(i32) -> i32 = unsafe { symbol(c"aclrtResetDeviceResLimit") };
    if internal() || !enabled() {
        return unsafe { real(device) };
    }
    let policy = policy();
    let _internal = InternalGuard::enter();
    let mut map = devices(policy);
    apply(&mut map, device, policy.request.unwrap());
    let rc = unsafe { real(device) };
    if rc == 0 {
        map.get_mut(&device).unwrap().applied = false;
        apply(&mut map, device, policy.request.unwrap());
    }
    rc
}

fn stream_device(stream: *mut c_void) -> i32 {
    crate::ownership::owner_for_stream(stream)
        .unwrap_or_else(|| fatal("cannot determine the owner of an untracked stream"))
        .device
}

/// # Safety
/// `stream` must be a valid live stream for the current context, or null for the
/// default stream as permitted by CANN.
pub unsafe fn set_stream_resource(stream: *mut c_void, resource: i32, value: u32) -> i32 {
    let real: StreamSet = unsafe { symbol(c"aclrtSetStreamResLimit") };
    if internal() || !enabled() || !(CUBE..=VECTOR).contains(&resource) {
        return unsafe { real(stream, resource, value) };
    }
    let policy = policy();
    let _internal = InternalGuard::enter();
    let mut map = devices(policy);
    let device = stream_device(stream);
    apply(&mut map, device, policy.request.unwrap());
    let cap = map[&device].limit[resource as usize];
    let rc = unsafe { real(stream, resource, value.min(cap)) };
    if rc == 0 {
        let get: StreamGet = unsafe { symbol(c"aclrtGetStreamResLimit") };
        let mut readback = 0;
        if unsafe { get(stream, resource, &mut readback) } != 0 || readback > cap {
            fatal("stream override exceeds the resource budget");
        }
    }
    rc
}

/// # Safety
/// `stream` must be a valid live stream for the current context, or null for the
/// default stream as permitted by CANN.
pub unsafe fn reset_stream_resources(stream: *mut c_void) -> i32 {
    let real: unsafe extern "C" fn(*mut c_void) -> i32 =
        unsafe { symbol(c"aclrtResetStreamResLimit") };
    if internal() || !enabled() {
        return unsafe { real(stream) };
    }
    let policy = policy();
    let _internal = InternalGuard::enter();
    let mut map = devices(policy);
    let device = stream_device(stream);
    apply(&mut map, device, policy.request.unwrap());
    let rc = unsafe { real(stream) };
    if rc == 0 {
        let set: StreamSet = unsafe { symbol(c"aclrtSetStreamResLimit") };
        let get: StreamGet = unsafe { symbol(c"aclrtGetStreamResLimit") };
        for resource in CUBE..=VECTOR {
            let cap = map[&device].limit[resource as usize];
            if unsafe { set(stream, resource, cap) } != 0 {
                fatal("cannot restore stream resource budget");
            }
            let mut readback = 0;
            if unsafe { get(stream, resource, &mut readback) } != 0 || readback != cap {
                fatal("stream resource reset readback mismatch");
            }
        }
    }
    rc
}

#[cfg(test)]
mod allocation_properties {
    use super::{Request, allocation};
    use std::num::NonZeroU32;

    #[test]
    fn group_allocations_preserve_ratio_and_round_up_monotonically() {
        for cube in 1..=64u32 {
            for vector in 1..=64u32 {
                let mut previous = [0, 0];
                for percent in 1..=100 {
                    let limits = allocation([cube, vector], Request::Percent(percent));
                    assert!(limits[0] >= previous[0] && limits[1] >= previous[1]);
                    assert!(limits[0] > 0 && limits[0] <= cube);
                    assert!(limits[1] > 0 && limits[1] <= vector);
                    assert_eq!(
                        u64::from(limits[0]) * u64::from(vector),
                        u64::from(limits[1]) * u64::from(cube)
                    );
                    assert!(u64::from(limits[0]) * 100 >= u64::from(cube) * u64::from(percent));
                    previous = limits;
                }
                assert_eq!(previous, [cube, vector]);
                assert!(
                    allocation([cube, vector], Request::Groups(NonZeroU32::new(1).unwrap()))[0] > 0
                );
            }
        }
    }
}
