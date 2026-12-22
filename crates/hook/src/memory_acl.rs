//! Memory entry points for AscendCL runtimes that dispatch directly to the ACL implementation.

use std::ffi::c_void;

use limiter::worker::AllocationKind;

use crate::memory;

/// Each ACL hook and its explicit-handle lookup must agree on the same native backend.
macro_rules! memory_symbols {
    ($($name:ident),+ $(,)?) => {
        #[allow(non_upper_case_globals)]
        mod native {
            use std::sync::atomic::AtomicPtr;
            $(pub(super) static $name: AtomicPtr<libc::c_void> = AtomicPtr::new(std::ptr::null_mut());)+
        }

        #[cfg(all(target_os = "linux", target_env = "gnu", any(target_arch = "aarch64", target_arch = "x86_64")))]
        pub(crate) fn binding(name: &[u8]) -> Option<(*mut c_void, &'static std::sync::atomic::AtomicPtr<c_void>)> {
            $(if name == stringify!($name).as_bytes() {
                return Some(($name as *mut c_void, &native::$name));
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

macro_rules! virtual_allocators {
    ($($name:ident),+ $(,)?) => {
        $(
            #[unsafe(no_mangle)]
            /// # Safety
            /// The arguments must satisfy the native AscendCL allocation contract.
            pub unsafe extern "C" fn $name(output: *mut *mut c_void, size: usize, policy: i32) -> i32 {
                memory::allocate_virtual(output as u64, size as u64, false, || {
                    passthrough!(acl $name, (*mut *mut c_void, usize, i32), output, size, policy)
                        as u64
                }) as i32
            }
        )+
    };
}

virtual_allocators!(aclrtMalloc, aclrtMallocAlign32, aclrtMallocCached);

macro_rules! configured_allocators {
    ($($name:ident),+ $(,)?) => {
        $(
            #[unsafe(no_mangle)]
            /// # Safety
            /// The output and configuration must satisfy the native AscendCL allocation contract.
            pub unsafe extern "C" fn $name(
                output: *mut *mut c_void,
                size: usize,
                policy: i32,
                config: *mut c_void,
            ) -> i32 {
                let native = || {
                    passthrough!(
                        acl $name,
                        (*mut *mut c_void, usize, i32, *mut c_void),
                        output, size, policy, config
                    ) as u64
                };
                if output.is_null() || size == 0 || !limiter::config::vnpu_configuration_requested() {
                    return native() as i32;
                }
                memory::allocate_virtual(output as u64, size as u64, false, native) as i32
            }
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

#[unsafe(no_mangle)]
/// # Safety
/// The handle and properties must satisfy the native AscendCL physical allocation contract.
pub unsafe extern "C" fn aclrtMallocPhysical(
    handle: *mut *mut c_void,
    size: usize,
    prop: *const c_void,
    flags: u64,
) -> i32 {
    let native = || {
        passthrough!(
            acl aclrtMallocPhysical,
            (*mut *mut c_void, usize, *const c_void, u64),
            handle, size, prop, flags
        ) as u64
    };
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
}

macro_rules! free_wrappers {
    ($($name:ident => $kind:ident),+ $(,)?) => {
        $(
            #[unsafe(no_mangle)]
            /// # Safety
            /// The handle must satisfy the native AscendCL free contract.
            pub unsafe extern "C" fn $name(handle: *mut c_void) -> i32 {
                memory::free_with_accounting(handle as u64, AllocationKind::$kind, || {
                    passthrough!(acl $name, (*mut c_void), handle) as u64
                }) as i32
            }
        )+
    };
}

free_wrappers!(aclrtFree => Virtual, aclrtFreeWithDevSync => Virtual, aclrtFreePhysical => Physical);

#[unsafe(no_mangle)]
/// # Safety
/// The pointers must satisfy the native AscendCL retain contract.
pub unsafe extern "C" fn aclrtMemRetainAllocationHandle(
    address: *mut c_void,
    handle: *mut *mut c_void,
) -> i32 {
    memory::retain_with_accounting(handle as u64, || {
        passthrough!(
            acl aclrtMemRetainAllocationHandle, (*mut c_void, *mut *mut c_void), address, handle
        ) as u64
    }) as i32
}

#[unsafe(no_mangle)]
/// # Safety
/// The output pointers must satisfy the native AscendCL query contract.
pub unsafe extern "C" fn aclrtGetMemInfo(attr: i32, free: *mut usize, total: *mut usize) -> i32 {
    let native = || {
        passthrough!(acl aclrtGetMemInfo, (i32, *mut usize, *mut usize), attr, free, total) as u64
    };
    let result = unsafe { memory::query_hbm(free, total, native) };
    result as i32
}
