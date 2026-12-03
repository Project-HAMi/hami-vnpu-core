//! Memory entry points for AscendCL runtimes that dispatch directly to the ACL implementation.

use std::ffi::c_void;

use limiter::worker::AllocationKind;

use crate::memory;

macro_rules! virtual_allocators {
    ($($name:ident),+ $(,)?) => {
        $(
            #[unsafe(no_mangle)]
            /// # Safety
            /// The arguments must satisfy the native AscendCL allocation contract.
            pub unsafe extern "C" fn $name(output: *mut *mut c_void, size: usize, policy: i32) -> i32 {
                memory::allocate_virtual(output as u64, size as u64, false, || {
                    passthrough!(stringify!($name), (*mut *mut c_void, usize, i32) -> i32, output, size, policy)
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
                        stringify!($name),
                        (*mut *mut c_void, usize, i32, *mut c_void) -> i32,
                        output, size, policy, config
                    ) as u64
                };
                if output.is_null() || size == 0 || !limiter::config::vnpu_configuration_requested() {
                    return native() as i32;
                }
                match unsafe { memory::configured_device(config as u64) } {
                    Ok(Some(device)) => memory::allocate_on_device(
                        output as u64, size as u64, device, AllocationKind::Virtual, false, native,
                    ) as i32,
                    Ok(None) => memory::allocate_virtual(output as u64, size as u64, false, native) as i32,
                    Err(()) => native() as i32,
                }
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
            "aclrtMallocPhysical",
            (*mut *mut c_void, usize, *const c_void, u64) -> i32,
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
                    passthrough!(stringify!($name), (*mut c_void) -> i32, handle) as u64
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
            "aclrtMemRetainAllocationHandle", (*mut c_void, *mut *mut c_void) -> i32, address, handle
        ) as u64
    }) as i32
}

#[unsafe(no_mangle)]
/// # Safety
/// The output pointers must satisfy the native AscendCL query contract.
pub unsafe extern "C" fn aclrtGetMemInfo(attr: i32, free: *mut usize, total: *mut usize) -> i32 {
    let native = || {
        passthrough!("aclrtGetMemInfo", (i32, *mut usize, *mut usize) -> i32, attr, free, total)
            as u64
    };
    let result = unsafe { memory::query_hbm(free, total, native) };
    result as i32
}
