//! Shared accounting for virtual device allocation entry points.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::AtomicPtr;

use limiter::externed_api::{
    RT_ERROR_MEMORY_ALLOCATION, RT_ERROR_NONE, rtGetDevice, rtGetDevicePhyIdByIndex,
};
use limiter::worker::{AclCharge, AllocationKind, SchedulerClient};

const MAX_NATIVE_DEPTH: usize = 32;

#[derive(Clone, Copy)]
pub(crate) struct AclAllocator {
    pub free: fn(*mut c_void) -> i32,
    pub charge: fn(u64, u64, bool) -> AclCharge,
    pub padded: bool,
}

#[derive(Clone, Copy)]
enum Allocator {
    Acl(AclAllocator),
    Runtime(extern "C" fn(u64) -> u64),
    Physical,
}

pub(crate) fn device_charge(size: u64, page: u64) -> AclCharge {
    let aligned = size.checked_next_multiple_of(page).unwrap_or(u64::MAX);
    if page == 4096 {
        AclCharge::DeviceChunks(aligned)
    } else {
        AclCharge::Bytes(aligned)
    }
}

#[repr(C)]
#[derive(Default)]
struct RuntimeAttributes {
    memory_type: u32,
    location_type: u32,
    device: u32,
    page_size: u32,
}

/// DVPP suballocations use 4 KiB units even when the pool reports 2 MiB pages.
fn runtime_charge(pointer: u64, size: u64) -> AclCharge {
    type Query = unsafe extern "C" fn(*mut RuntimeAttributes, *const c_void) -> i32;
    static QUERY: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    const RT_MEMORY_TYPE_DEVICE: u32 = 2;
    const RT_MEMORY_TYPE_DVPP: u32 = 4;
    const RT_MEMORY_LOC_DEVICE: u32 = 1;
    let Some(address) = limiter::dynamic::resolve_sdk_symbol(&QUERY, c"rtPointerGetAttributes")
    else {
        return AclCharge::Bytes(size);
    };
    let query: Query = unsafe { std::mem::transmute(address) };
    let mut attrs = RuntimeAttributes::default();
    let rc = unsafe { query(&mut attrs, pointer as *const c_void) };
    if rc != 0 || attrs.location_type != RT_MEMORY_LOC_DEVICE {
        return AclCharge::Bytes(size);
    }
    match attrs.memory_type {
        RT_MEMORY_TYPE_DEVICE if attrs.page_size.is_power_of_two() => {
            device_charge(size, u64::from(attrs.page_size))
        }
        RT_MEMORY_TYPE_DVPP => {
            AclCharge::Bytes(size.checked_next_multiple_of(4096).unwrap_or(u64::MAX))
        }
        _ => AclCharge::Bytes(size),
    }
}

/// One same-card runtime allocation may use the enclosing ACL reservation.
#[derive(Clone, Copy)]
struct AclReservation {
    client: &'static SchedulerClient,
    requested: u64,
    reserved: u64,
    /// A partially covered delegate must settle its charge even if ACL fails or returns a different pointer.
    partial_allocator: Option<AclAllocator>,
}

#[derive(Clone, Copy)]
struct State {
    pid: u32,
    initializing: bool,
    depth: usize,
    outputs: [u64; MAX_NATIVE_DEPTH],
    acl_reservation: Option<AclReservation>,
}

impl State {
    const fn new(pid: u32) -> Self {
        Self {
            pid,
            initializing: false,
            depth: 0,
            outputs: [0; MAX_NATIVE_DEPTH],
            acl_reservation: None,
        }
    }
}

thread_local! { static STATE: Cell<State> = const { Cell::new(State::new(0)) }; }

fn state() -> State {
    let pid = std::process::id();
    STATE.with(|cell| {
        let mut state = cell.get();
        if state.pid != pid {
            // A fork inside a native callback must not inherit a quota bypass.
            // The normal per-device/spatial process checks still run below.
            state = State::new(pid);
            cell.set(state);
        }
        state
    })
}

struct Initializing(u32);

impl Initializing {
    fn enter() -> Self {
        let mut state = state();
        state.initializing = true;
        STATE.with(|cell| cell.set(state));
        Self(state.pid)
    }
}

impl Drop for Initializing {
    fn drop(&mut self) {
        let mut state = state();
        if state.pid == self.0 {
            state.initializing = false;
            STATE.with(|cell| cell.set(state));
        }
    }
}

struct NativeCall(u32);

impl NativeCall {
    fn enter(output: u64) -> Option<Self> {
        let mut state = state();
        if state.depth == MAX_NATIVE_DEPTH {
            return None;
        }
        state.outputs[state.depth] = output;
        state.depth += 1;
        STATE.with(|cell| cell.set(state));
        Some(Self(state.pid))
    }
}

impl Drop for NativeCall {
    fn drop(&mut self) {
        let mut state = state();
        if state.pid == self.0 {
            state.depth -= 1;
            STATE.with(|cell| cell.set(state));
        }
    }
}

fn invoke(output: u64, native: impl FnOnce() -> u64) -> u64 {
    let Some(_call) = NativeCall::enter(output) else {
        return RT_ERROR_MEMORY_ALLOCATION;
    };
    native()
}

pub(crate) fn allocate_virtual(
    output: u64,
    size: u64,
    legacy_malloc: bool,
    free: extern "C" fn(u64) -> u64,
    native: impl FnOnce() -> u64,
) -> u64 {
    allocate(
        output,
        size,
        Allocator::Runtime(free),
        legacy_malloc,
        crate::npu_limiter,
        native,
    )
}

pub(crate) fn allocate_acl(
    output: *mut *mut c_void,
    size: usize,
    allocator: AclAllocator,
    native: impl FnOnce() -> u64,
) -> i32 {
    allocate(
        output as u64,
        size as u64,
        Allocator::Acl(allocator),
        false,
        crate::npu_limiter,
        native,
    ) as i32
}

pub(crate) fn allocate_physical(
    output: u64,
    size: u64,
    device: i32,
    legacy_malloc: bool,
    native: impl FnOnce() -> u64,
) -> u64 {
    allocate(
        output,
        size,
        Allocator::Physical,
        legacy_malloc,
        || crate::npu_limiter_for_device(device),
        native,
    )
}

/// A successful delegate owns the reservation even if ACL later returns an error.
fn invoke_reserved(
    mut caller: State,
    output: u64,
    reservation: Option<AclReservation>,
    borrowed: bool,
    native: impl FnOnce() -> u64,
) -> (u64, bool) {
    if reservation.is_none() && caller.acl_reservation.is_none() {
        return (invoke(output, native), false);
    }
    STATE.set(State {
        acl_reservation: reservation,
        ..caller
    });
    let result = invoke(output, native);
    let after = state();
    if after.pid != caller.pid {
        return (result, false);
    }
    let transferred = reservation.is_some() && after.acl_reservation.is_none();
    if borrowed && (result == RT_ERROR_NONE || transferred) {
        caller.acl_reservation = None;
    }
    STATE.set(caller);
    (result, transferred)
}

/// Output slots can differ when ACL copies the device pointer from a temporary.
fn allocate(
    output: u64,
    size: u64,
    allocator: Allocator,
    legacy_malloc: bool,
    get_client: impl FnOnce() -> &'static SchedulerClient,
    native: impl FnOnce() -> u64,
) -> u64 {
    let current = state();
    if current.initializing
        || output == 0
        || size == 0
        || current.outputs[..current.depth].contains(&output)
    {
        return invoke(output, native);
    }
    let client = {
        let _initializing = Initializing::enter();
        get_client()
    };
    if !client.is_hbm_limited() {
        return invoke(output, native);
    }
    let (kind, acl) = match allocator {
        Allocator::Acl(acl) => (AllocationKind::Virtual, Some(acl)),
        Allocator::Runtime(_) => (AllocationKind::Virtual, None),
        Allocator::Physical => (AllocationKind::Physical, None),
    };
    let borrowed = current.acl_reservation.filter(|r| {
        kind == AllocationKind::Virtual && std::ptr::eq(r.client, client) && r.requested == size
    });
    let reserved = if let Some(r) = borrowed {
        r.reserved
    } else if client.check_memory_quota(size) == RT_ERROR_NONE {
        size
    } else {
        if kind == AllocationKind::Physical {
            return RT_ERROR_MEMORY_ALLOCATION;
        }
        let Some(bytes) = client.reserve_shared_hbm(size) else {
            return RT_ERROR_MEMORY_ALLOCATION;
        };
        bytes
    };
    let partial = reserved < size;
    let reservation = acl.map(|allocator| AclReservation {
        client,
        requested: size,
        reserved,
        partial_allocator: partial.then_some(allocator),
    });
    let (result, transferred) =
        invoke_reserved(current, output, reservation, borrowed.is_some(), native);
    if result != RT_ERROR_NONE {
        if partial && transferred && result == RT_ERROR_MEMORY_ALLOCATION {
            unsafe { std::ptr::write_unaligned(output as *mut u64, 0) };
        }
        if borrowed.is_some() || transferred {
            return result;
        }
        client.post_alloc_hbm_kind(0, reserved, result, kind);
        return if legacy_malloc {
            RT_ERROR_MEMORY_ALLOCATION
        } else {
            result
        };
    }
    let pointer = unsafe { std::ptr::read_unaligned(output as *const u64) };
    let mut booked = reserved;
    if !transferred || !client.owns_hbm_handle(pointer) {
        if transferred {
            booked = 0;
        }
        client.post_alloc_hbm_kind(pointer, booked, result, kind);
    } else if partial {
        return result;
    }
    let allocator = match (allocator, borrowed) {
        (Allocator::Runtime(_), Some(r)) => match r.partial_allocator {
            Some(acl) => Allocator::Acl(acl),
            None => return result,
        },
        _ => allocator,
    };
    let charge = match allocator {
        Allocator::Acl(acl) => (acl.charge)(pointer, size, acl.padded),
        Allocator::Runtime(_) => runtime_charge(pointer, size),
        Allocator::Physical => return result,
    };
    if matches!(charge, AclCharge::Bytes(n) if n == booked)
        || client.adjust_acl_hbm(pointer, charge)
    {
        return result;
    }
    let rc = match allocator {
        Allocator::Acl(acl) => {
            free_with_accounting(pointer, kind, || (acl.free)(pointer as *mut c_void) as u64)
        }
        Allocator::Runtime(free) => free(pointer),
        Allocator::Physical => unreachable!(),
    };
    if rc != RT_ERROR_NONE {
        crate::spatial::fatal("cannot release over-quota allocation");
    }
    unsafe { std::ptr::write_unaligned(output as *mut u64, 0) };
    RT_ERROR_MEMORY_ALLOCATION
}

#[repr(C)]
struct MallocAttribute {
    kind: u32,
    value: [u32; 2],
}

#[repr(C)]
struct MallocConfig {
    attrs: *const MallocAttribute,
    count: usize,
}

const _: () = {
    assert!(std::mem::size_of::<MallocAttribute>() == 12);
    assert!(std::mem::offset_of!(MallocAttribute, value) == 4);
    assert!(std::mem::size_of::<MallocConfig>() == 16);
};

pub(crate) fn resolve_physical_device(logical: i32) -> Option<u32> {
    let mut physical = 0;
    (logical >= 0 && unsafe { rtGetDevicePhyIdByIndex(logical as u32, &mut physical) } == 0)
        .then_some(physical)
}

pub(crate) fn valid_device(logical: i32) -> Option<i32> {
    resolve_physical_device(logical).map(|_| logical)
}

pub(crate) fn current_device() -> Option<i32> {
    let mut logical = -1;
    if unsafe { rtGetDevice(&mut logical) } != 0 {
        return None;
    }
    valid_device(logical)
}

/// The caller must provide a valid ACL or RTS allocation config when non-null.
pub(crate) unsafe fn configured_device(cfg: u64) -> Result<Option<i32>, ()> {
    if cfg == 0 {
        return Ok(None);
    }
    let config = unsafe { std::ptr::read_unaligned(cfg as *const MallocConfig) };
    if config.attrs.is_null() && config.count != 0 {
        return Err(());
    }
    const MEM_ATTR_DEVICE_ID: u32 = 2;
    let mut device = None;
    for index in 0..config.count {
        let attr = unsafe { config.attrs.add(index) };
        let kind = unsafe { std::ptr::addr_of!((*attr).kind).read_unaligned() };
        if kind == MEM_ATTR_DEVICE_ID {
            device = Some(unsafe {
                std::ptr::addr_of!((*attr).value)
                    .cast::<u32>()
                    .read_unaligned()
            });
        }
    }
    device
        .map(|value| i32::try_from(value).ok().and_then(valid_device).ok_or(()))
        .transpose()
}

/// Run the native query before selecting a card or reading its quota.
/// On native success, both non-null outputs must be writable for a byte count.
pub(crate) unsafe fn query_hbm(
    free: *mut usize,
    total: *mut usize,
    native: impl FnOnce() -> u64,
) -> u64 {
    let configured = limiter::config::vnpu_configuration_requested();
    if configured {
        limiter::config::validate_requested_limits()
            .unwrap_or_else(|error| crate::spatial::fatal(&error));
    }
    let spatial = configured && crate::spatial::enabled();
    let result = native();
    if result != RT_ERROR_NONE
        || !configured
        || free.is_null()
        || total.is_null()
        || state().initializing
    {
        return result;
    }
    let mut logical = -1;
    if unsafe { rtGetDevice(&mut logical) } != 0 {
        return result;
    }
    let _initializing = Initializing::enter();
    let Some(physical) = resolve_physical_device(logical) else {
        return result;
    };
    if spatial {
        crate::spatial::mark_device_use();
    }
    let client = crate::client_for_physical(physical);
    if let Some((quota_free, quota_total)) = client.hbm_quota_info() {
        unsafe {
            *free = (*free).min(quota_free);
            *total = (*total).min(quota_total);
        }
    }
    result
}

#[allow(non_snake_case)]
#[unsafe(no_mangle)]
/// # Safety
/// The output pointers must satisfy the CANN API's writable output contract.
pub unsafe extern "C" fn rtMemGetInfoEx(
    mem_info_type: u64,
    free: *mut usize,
    total: *mut usize,
) -> u64 {
    let native = || {
        passthrough!(
            "rtMemGetInfoEx",
            (u64, *mut usize, *mut usize),
            mem_info_type,
            free,
            total
        )
    };
    unsafe { query_hbm(free, total, native) }
}

// Free/retain aliases use a separate stack from allocation output pointers.
// Include the operation kind so equal virtual/physical numbers cannot collide.
#[derive(Clone, Copy)]
struct LifetimeState {
    pid: u32,
    depth: usize,
    keys: [(u8, u64); MAX_NATIVE_DEPTH],
}

impl LifetimeState {
    const fn new(pid: u32) -> Self {
        Self {
            pid,
            depth: 0,
            keys: [(0, 0); MAX_NATIVE_DEPTH],
        }
    }
}

thread_local! {
    static LIFETIME_STATE: Cell<LifetimeState> = const { Cell::new(LifetimeState::new(0)) };
}

struct LifetimeCall(u32);

impl LifetimeCall {
    fn enter(key: (u8, u64)) -> Option<(Self, bool)> {
        LIFETIME_STATE.with(|cell| {
            let mut state = cell.get();
            let pid = std::process::id();
            if state.pid != pid {
                state = LifetimeState::new(pid);
            }
            if state.depth == MAX_NATIVE_DEPTH {
                return None;
            }
            let alias = state.keys[..state.depth].contains(&key);
            state.keys[state.depth] = key;
            state.depth += 1;
            cell.set(state);
            Some((Self(pid), alias))
        })
    }
}

impl Drop for LifetimeCall {
    fn drop(&mut self) {
        LIFETIME_STATE.with(|cell| {
            let mut state = cell.get();
            if state.pid == self.0 {
                state.depth -= 1;
                cell.set(state);
            }
        });
    }
}

pub(crate) fn free_with_accounting(
    handle: u64,
    kind: AllocationKind,
    native: impl FnOnce() -> u64,
) -> u64 {
    let key = (
        if kind == AllocationKind::Virtual {
            0
        } else {
            1
        },
        handle,
    );
    let Some((_call, alias)) = LifetimeCall::enter(key) else {
        return RT_ERROR_MEMORY_ALLOCATION;
    };
    let ticket = if alias {
        None
    } else {
        crate::claim_hbm_free(handle, kind)
    };
    let result = native();
    if let Some(ticket) = ticket {
        ticket.finish(result);
    }
    result
}

pub(crate) fn retain_with_accounting(output: u64, native: impl FnOnce() -> u64) -> u64 {
    let Some((_call, alias)) = LifetimeCall::enter((2, output)) else {
        return RT_ERROR_MEMORY_ALLOCATION;
    };
    let ticket = if alias {
        None
    } else {
        Some(crate::prepare_hbm_retain())
    };
    let result = native();
    let handle = if result == RT_ERROR_NONE && output != 0 {
        Some(unsafe { *(output as *const u64) })
    } else {
        None
    };
    if let Some(ticket) = ticket {
        ticket.finish(handle);
    }
    result
}
