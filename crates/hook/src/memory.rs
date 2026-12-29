//! Shared accounting for virtual device allocation entry points.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::AtomicPtr;

use limiter::externed_api::{
    RT_ERROR_MEMORY_ALLOCATION, RT_ERROR_NONE, rtGetDevice, rtGetDevicePhyIdByIndex,
};
use limiter::worker::{
    AclCharge, AllocationKind, AllocationOrigin, HbmTransaction, SchedulerClient, SettlementError,
};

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

#[derive(Clone, Copy)]
struct State {
    pid: u32,
    initializing: bool,
    depth: usize,
    outputs: [u64; MAX_NATIVE_DEPTH],
}

impl State {
    const fn new(pid: u32) -> Self {
        Self {
            pid,
            initializing: false,
            depth: 0,
            outputs: [0; MAX_NATIVE_DEPTH],
        }
    }
}

thread_local! {
    static STATE: Cell<State> = const { Cell::new(State::new(0)) };
    static ACL_TRANSACTION: Cell<Option<(HbmTransaction<'static>, AclAllocator)>> = const { Cell::new(None) };
}

fn state() -> State {
    let pid = std::process::id();
    STATE.with(|cell| {
        let mut state = cell.get();
        if state.pid != pid {
            // A fork inside a native callback must not inherit a quota bypass.
            // The normal per-device/spatial process checks still run below.
            ACL_TRANSACTION.set(None);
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

impl Allocator {
    fn settlement(
        self,
        pointer: u64,
        size: u64,
    ) -> (AclCharge, impl FnOnce(&SchedulerClient) -> u64) {
        let charge = match self {
            Self::Acl(acl) => (acl.charge)(pointer, size, acl.padded),
            Self::Runtime(_) => runtime_charge(pointer, size),
            Self::Physical => unreachable!("physical allocations settle at reservation size"),
        };
        let release = move |owner: &SchedulerClient| {
            release_hbm(
                pointer,
                AllocationKind::Virtual,
                Release::Compensating(owner),
                || match self {
                    Self::Acl(acl) => (acl.free)(pointer as *mut c_void) as u64,
                    Self::Runtime(free) => free(pointer),
                    Self::Physical => unreachable!(),
                },
            )
        };
        (charge, release)
    }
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
    let kind = match allocator {
        Allocator::Physical => AllocationKind::Physical,
        _ => AllocationKind::Virtual,
    };
    let mut parent = ACL_TRANSACTION.take();
    let (mut transaction, lender) = match parent.take_if(|(tx, _)| tx.can_lend(client, size, kind))
    {
        Some((tx, acl)) => (tx, Some(acl)),
        None => {
            let Some(tx) = client.begin_hbm(size, kind) else {
                ACL_TRANSACTION.set(parent);
                return RT_ERROR_MEMORY_ALLOCATION;
            };
            (tx, None)
        }
    };
    let result = if let Allocator::Acl(acl) = allocator {
        ACL_TRANSACTION.set(Some((transaction, acl)));
        let result = invoke(output, native);
        let Some((returned, _)) = ACL_TRANSACTION.take() else {
            return result;
        };
        transaction = returned;
        result
    } else {
        invoke(output, native)
    };
    if current.pid != STATE.get().pid {
        return result;
    }
    ACL_TRANSACTION.set(parent);
    let native = if result == RT_ERROR_NONE {
        Ok(unsafe { std::ptr::read_unaligned(output as *const u64) })
    } else {
        Err(result)
    };
    let (origin, backend) = match (lender, allocator) {
        (Some(acl), Allocator::Runtime(_)) => {
            (AllocationOrigin::NestedRuntime, Allocator::Acl(acl))
        }
        (Some(_), _) => (AllocationOrigin::NestedAcl, allocator),
        (None, _) => (AllocationOrigin::Direct, allocator),
    };
    let settlement =
        transaction.finish(origin, native, |pointer| backend.settlement(pointer, size));
    if let Some(acl) = lender {
        ACL_TRANSACTION.set(Some((transaction, acl)));
    }
    match settlement {
        Ok(()) => RT_ERROR_NONE,
        Err(SettlementError::Native(_)) if legacy_malloc && lender.is_none() => {
            RT_ERROR_MEMORY_ALLOCATION
        }
        Err(SettlementError::Native(rc)) => rc,
        Err(SettlementError::OverQuota) => {
            unsafe { std::ptr::write_unaligned(output as *mut u64, 0) };
            RT_ERROR_MEMORY_ALLOCATION
        }
        Err(SettlementError::ReleaseFailed) => {
            crate::spatial::fatal("cannot release over-quota allocation")
        }
    }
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
    fn free(kind: AllocationKind, handle: u64) -> Option<(Self, bool)> {
        Self::enter((u8::from(kind == AllocationKind::Physical), handle))
    }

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
    release_hbm(handle, kind, Release::Ordinary, native)
}

enum Release<'a> {
    Ordinary,
    Compensating(&'a SchedulerClient),
}

fn release_hbm(
    handle: u64,
    kind: AllocationKind,
    release: Release<'_>,
    native: impl FnOnce() -> u64,
) -> u64 {
    let Some((_call, alias)) = LifetimeCall::free(kind, handle) else {
        return RT_ERROR_MEMORY_ALLOCATION;
    };
    let ticket = match release {
        Release::Ordinary if alias => None,
        Release::Ordinary => crate::claim_hbm_free(handle, kind),
        Release::Compensating(owner) => {
            let Some(ticket) = owner.claim_hbm_free(handle, kind) else {
                return RT_ERROR_MEMORY_ALLOCATION;
            };
            Some(ticket)
        }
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
