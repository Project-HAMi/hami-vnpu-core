//! Memory entry points for AscendCL runtimes that dispatch directly to the ACL implementation.

use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use limiter::worker::{AclCharge, AllocationKind};

use crate::memory::{self, AclAllocator};

/// Declare the linked export and explicit-handle binding together. The two
/// calls may resolve to different SDK libraries.
macro_rules! acl_hooks {
    ($($name:ident($($arg:ident: $ty:ty),+ $(,)?) |$native:ident| $body:block)+) => {
        $(acl_hooks!(@declare $name($($arg: $ty),+) |$native| $body);)+

        #[cfg(all(target_os = "linux", target_env = "gnu", any(target_arch = "aarch64", target_arch = "x86_64")))]
        pub(crate) fn binding(name: &[u8]) -> Option<crate::dlsym::Binding> {
            $(if name == stringify!($name).as_bytes() {
                return Some(crate::dlsym::Binding {
                    linked: $name as *mut c_void,
                    explicit: $name::invoke::<true> as *mut c_void,
                    cache: &$name::HANDLE,
                });
            })+
            None
        }
    };
    (@declare $name:ident($($arg:ident: $ty:ty),+) |$native:ident| $body:block) => {
        #[unsafe(no_mangle)]
        /// # Safety
        /// The arguments must satisfy the corresponding native AscendCL contract.
        pub unsafe extern "C" fn $name($($arg: $ty),+) -> i32 {
            unsafe { $name::invoke::<false>($($arg),+) }
        }

        #[allow(non_snake_case)]
        mod $name {
            use super::*;

            static LINKED: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
            pub(super) static HANDLE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

            pub(super) unsafe extern "C" fn invoke<const EXPLICIT: bool>($($arg: $ty),+) -> i32 {
                let cache = if EXPLICIT { &HANDLE } else { &LINKED };
                let $native = || {
                    passthrough!(@cached cache, stringify!($name), ($($ty),+) -> i32, -1; $($arg),+) as u64
                };
                $body
            }
        }
    };
}

/// An explicit allocator may need rollback before the application looks up aclrtFree.
fn rollback<const EXPLICIT: bool>(allocator: &AtomicPtr<c_void>, pointer: *mut c_void) -> i32 {
    if !EXPLICIT {
        return unsafe { aclrtFree(pointer) };
    }
    let Some(address) = limiter::dynamic::provider_symbol(allocator, c"aclrtFree") else {
        return -1;
    };
    let free: unsafe extern "C" fn(*mut c_void) -> i32 = unsafe { std::mem::transmute(address) };
    unsafe { free(pointer) }
}

#[repr(C, packed(4))]
#[derive(Default)]
struct PointerAttributes {
    device: u32,
    location_type: i32,
    page_size: u32,
    host_pointer: *mut c_void,
    device_pointer: *mut c_void,
}

/// Match AscendCL's AICoreSpec padding and its default on older runtimes.
fn padding_size() -> u64 {
    static PADDING: AtomicU64 = AtomicU64::new(u64::MAX);
    let cached = PADDING.load(Ordering::Relaxed);
    if cached != u64::MAX {
        return cached;
    }
    let padding = soc_padding().unwrap_or(32);
    PADDING.store(padding, Ordering::Relaxed);
    padding
}

fn soc_padding() -> Option<u64> {
    type GetSpec = unsafe extern "C" fn(*const c_char, *const c_char, *mut c_char, u32) -> i32;
    let address = limiter::dynamic::sdk_symbol(c"rtGetSocSpec")?;
    let get_spec: GetSpec = unsafe { std::mem::transmute(address) };
    let mut value = [0u8; 32];
    let result = unsafe {
        get_spec(
            c"AICoreSpec".as_ptr(),
            c"padding_size".as_ptr(),
            value.as_mut_ptr().cast(),
            value.len() as u32,
        )
    };
    if result != 0 {
        return None;
    }
    CStr::from_bytes_until_nul(&value)
        .ok()?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

/// A large virtual address range may exceed the physical backing of an ACL allocation.
fn charge(
    binding: &AtomicPtr<c_void>,
    attributes: &AtomicPtr<c_void>,
    pointer: u64,
    size: u64,
    padded: bool,
) -> AclCharge {
    type GetAttributes = unsafe extern "C" fn(*const c_void, *mut PointerAttributes) -> i32;
    let mut address = attributes.load(Ordering::Acquire);
    if address.is_null() {
        let Some(symbol) = limiter::dynamic::provider_symbol(binding, c"aclrtPointerGetAttributes")
        else {
            return AclCharge::Bytes(size);
        };
        address = symbol;
        attributes.store(address, Ordering::Release);
    }
    let query: GetAttributes = unsafe { std::mem::transmute(address) };
    let mut attrs = PointerAttributes::default();
    let result = unsafe { query(pointer as *const c_void, &mut attrs) };
    let page = u64::from(attrs.page_size);
    if result != 0 || attrs.location_type != ACL_MEM_LOCATION_TYPE_DEVICE || !page.is_power_of_two()
    {
        return AclCharge::Bytes(size);
    }
    let padding = if padded { padding_size() } else { 0 };
    memory::device_charge(size.saturating_add(padding), page)
}

macro_rules! allocate {
    ($output:expr, $size:expr, $padded:expr, $native:expr) => {{
        static ATTRIBUTES: [AtomicPtr<c_void>; 2] =
            [const { AtomicPtr::new(std::ptr::null_mut()) }; 2];
        let allocator = AclAllocator {
            free: |p| rollback::<EXPLICIT>(&HANDLE, p),
            charge: |p, n, padded| {
                let binding = if EXPLICIT { &HANDLE } else { &LINKED };
                charge(binding, &ATTRIBUTES[EXPLICIT as usize], p, n, padded)
            },
            padded: $padded,
        };
        memory::allocate_acl($output, $size, allocator, $native)
    }};
}

#[repr(C)]
struct PhysicalMemProp {
    _handle_type: i32,
    _allocation_type: i32,
    _memory_attr: i32,
    location_id: u32,
    location_type: i32,
    _reserved: u64,
}

const ACL_MEM_LOCATION_TYPE_DEVICE: i32 = 1;

fn configured_allocation(output: *mut *mut c_void, size: usize) -> bool {
    !output.is_null() && size != 0 && limiter::config::vnpu_configuration_requested()
}

acl_hooks! {
    aclrtMalloc(output: *mut *mut c_void, size: usize, policy: i32) |native| {
        allocate!(output, size, !matches!(policy, 6 | 7), native)
    }
    aclrtMallocAlign32(output: *mut *mut c_void, size: usize, policy: i32) |native| {
        allocate!(output, size, false, native)
    }
    aclrtMallocCached(output: *mut *mut c_void, size: usize, policy: i32) |native| {
        allocate!(output, size, !matches!(policy, 6 | 7), native)
    }
    aclrtMallocWithCfg(
        output: *mut *mut c_void, size: usize, policy: i32, config: *mut c_void,
    ) |native| {
        if !configured_allocation(output, size) {
            return native() as i32;
        }
        allocate!(output, size, false, native)
    }
    aclrtMallocForTaskScheduler(
        output: *mut *mut c_void, size: usize, policy: i32, config: *mut c_void,
    ) |native| {
        if !configured_allocation(output, size) {
            return native() as i32;
        }
        allocate!(output, size, false, native)
    }
    aclrtMallocPhysical(
        handle: *mut *mut c_void,
        size: usize,
        prop: *const c_void,
        flags: u64,
    ) |native| {
        if !configured_allocation(handle, size) || prop.is_null() {
            return native() as i32;
        }
        let prop = prop.cast::<PhysicalMemProp>();
        let location_type = unsafe { std::ptr::addr_of!((*prop).location_type).read_unaligned() };
        if location_type != ACL_MEM_LOCATION_TYPE_DEVICE {
            return native() as i32;
        }
        let location_id = unsafe { std::ptr::addr_of!((*prop).location_id).read_unaligned() };
        let Some(device) = i32::try_from(location_id)
            .ok()
            .and_then(memory::valid_device)
        else {
            return native() as i32;
        };
        memory::allocate_physical(handle as u64, size as u64, device, false, native) as i32
    }
    aclrtFree(handle: *mut c_void) |native| {
        memory::free_with_accounting(handle as u64, AllocationKind::Virtual, native) as i32
    }
    aclrtFreeWithDevSync(handle: *mut c_void) |native| {
        memory::free_with_accounting(handle as u64, AllocationKind::Virtual, native) as i32
    }
    aclrtFreePhysical(handle: *mut c_void) |native| {
        memory::free_with_accounting(handle as u64, AllocationKind::Physical, native) as i32
    }
    aclrtMemRetainAllocationHandle(address: *mut c_void, handle: *mut *mut c_void) |native| {
        memory::retain_with_accounting(handle as u64, native) as i32
    }
    aclrtGetMemInfo(attr: i32, free: *mut usize, total: *mut usize) |native| {
        unsafe { memory::query_hbm(free, total, native) as i32 }
    }
}
