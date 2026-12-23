//! Memory entry points for AscendCL runtimes that dispatch directly to the ACL implementation.

use std::ffi::c_void;
use std::sync::atomic::AtomicPtr;

use limiter::worker::AllocationKind;

use crate::memory;

/// Linked calls and an explicit AscendCL handle can resolve to different SDK libraries.
macro_rules! acl_hook {
    ($name:ident($($arg:ident: $ty:ty),+ $(,)?) |$native:ident| $body:block) => {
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

macro_rules! memory_symbols {
    ($($name:ident),+ $(,)?) => {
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
}

memory_symbols!(
    aclrtMalloc,
    aclrtMallocAlign32,
    aclrtMallocCached,
    aclrtMallocWithCfg,
    aclrtMallocForTaskScheduler,
    aclrtMallocPhysical,
    aclrtFree,
    aclrtFreeWithDevSync,
    aclrtFreePhysical,
    aclrtMemRetainAllocationHandle,
    aclrtGetMemInfo,
);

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

macro_rules! virtual_allocators {
    ($($name:ident),+ $(,)?) => {
        $(
            acl_hook!($name(output: *mut *mut c_void, size: usize, policy: i32) |native| {
                memory::allocate_acl(output, size, |p| rollback::<EXPLICIT>(&HANDLE, p), native)
            });
        )+
    };
}

virtual_allocators!(aclrtMalloc, aclrtMallocAlign32, aclrtMallocCached);

macro_rules! configured_allocators {
    ($($name:ident),+ $(,)?) => {
        $(
            acl_hook!($name(output: *mut *mut c_void, size: usize, policy: i32, config: *mut c_void) |native| {
                if output.is_null() || size == 0 || !limiter::config::vnpu_configuration_requested() {
                    return native() as i32;
                }
                memory::allocate_acl(output, size, |p| rollback::<EXPLICIT>(&HANDLE, p), native)
            });
        )+
    };
}

configured_allocators!(aclrtMallocWithCfg, aclrtMallocForTaskScheduler);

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

acl_hook!(aclrtMallocPhysical(
    handle: *mut *mut c_void,
    size: usize,
    prop: *const c_void,
    flags: u64,
) |native| {
    if handle.is_null()
        || size == 0
        || prop.is_null()
        || !limiter::config::vnpu_configuration_requested()
    {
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
    memory::allocate_on_device(
        handle as u64,
        size as u64,
        device,
        AllocationKind::Physical,
        false,
        native,
    ) as i32
});

macro_rules! free_wrappers {
    ($($name:ident => $kind:ident),+ $(,)?) => {
        $(
            acl_hook!($name(handle: *mut c_void) |native| {
                memory::free_with_accounting(handle as u64, AllocationKind::$kind, native) as i32
            });
        )+
    };
}

free_wrappers!(aclrtFree => Virtual, aclrtFreeWithDevSync => Virtual, aclrtFreePhysical => Physical);

acl_hook!(aclrtMemRetainAllocationHandle(address: *mut c_void, handle: *mut *mut c_void) |native| {
    memory::retain_with_accounting(handle as u64, native) as i32
});

acl_hook!(aclrtGetMemInfo(attr: i32, free: *mut usize, total: *mut usize) |native| {
    unsafe { memory::query_hbm(free, total, native) as i32 }
});
