#![allow(non_snake_case)]
use std::ffi::c_void;

use limiter::worker::AllocationKind;

#[unsafe(no_mangle)]
pub extern "C" fn rtAicpuKernelLaunchExWithArgs(
    kernelType: u32,
    opName: u64,
    blockDim: u32,
    argsInfo: u64,
    smDesc: u64,
    stm: u64,
    flags: u32,
) -> u64 {
    crate::host_args::submit_legacy_launch(stm, || {
        passthrough!(
            "rtAicpuKernelLaunchExWithArgs",
            (u32, u64, u32, u64, u64, u64, u32),
            kernelType,
            opName,
            blockDim,
            argsInfo,
            smDesc,
            stm,
            flags
        )
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn rtAicpuKernelLaunchWithFlag(
    launchNames: u64,
    blockDim: u32,
    argsInfo: u64,
    smDesc: u64,
    stm: u64,
    flags: u32,
) -> u64 {
    crate::host_args::submit_legacy_launch(stm, || {
        passthrough!(
            "rtAicpuKernelLaunchWithFlag",
            (u64, u32, u64, u64, u64, u32),
            launchNames,
            blockDim,
            argsInfo,
            smDesc,
            stm,
            flags
        )
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn rtKernelLaunchWithFlagV2(
    stubFunc: u64,
    blockDim: u32,
    argsInfo: u64,
    smDesc: u64,
    stm: u64,
    flags: u32,
    cfgInfo: u64,
) -> u64 {
    crate::host_args::submit_legacy_launch(stm, || {
        passthrough!(
            "rtKernelLaunchWithFlagV2",
            (u64, u32, u64, u64, u64, u32, u64),
            stubFunc,
            blockDim,
            argsInfo,
            smDesc,
            stm,
            flags,
            cfgInfo
        )
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn rtKernelLaunchWithHandleV2(
    handle: u64,
    tilingKey: u64,
    blockDim: u32,
    argsInfo: u64,
    smDesc: u64,
    stm: u64,
    cfgInfo: u64,
) -> u64 {
    crate::host_args::submit_legacy_launch(stm, || {
        passthrough!(
            "rtKernelLaunchWithHandleV2",
            (u64, u64, u32, u64, u64, u64, u64),
            handle,
            tilingKey,
            blockDim,
            argsInfo,
            smDesc,
            stm,
            cfgInfo
        )
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn rtModelExecute(mdl: u64, stm: u64, flag: u32) -> u64 {
    crate::host_args::submit_legacy_launch(stm, || {
        passthrough!("rtModelExecute", (u64, u64, u32), mdl, stm, flag)
    })
}

#[unsafe(no_mangle)]
/// # Safety
/// The model must be valid for synchronous CANN execution.
pub unsafe extern "C" fn aclmdlRIExecute(model: *mut c_void, timeout: i32) -> i32 {
    crate::host_args::submit_sync_model(
        timeout,
        |remaining| passthrough!("aclmdlRIExecute", (*mut c_void, i32) -> i32, -1; model, remaining),
    )
}

#[unsafe(no_mangle)]
/// # Safety
/// The model and stream must satisfy the CANN graph replay contract.
pub unsafe extern "C" fn aclmdlRIExecuteAsync(model: *mut c_void, stream: *mut c_void) -> i32 {
    crate::host_args::submit_acl_launch(
        stream as u64,
        || true,
        || passthrough!("aclmdlRIExecuteAsync", (*mut c_void, *mut c_void) -> i32, -1; model, stream),
    )
}

#[unsafe(no_mangle)]
/// # Safety
/// The stream and task group must satisfy the CANN task update contract.
pub unsafe extern "C" fn aclmdlRICaptureTaskUpdateBegin(
    stream: *mut c_void,
    group: *mut c_void,
) -> i32 {
    crate::host_args::submit_graph_update(
        stream as u64,
        true,
        || passthrough!("aclmdlRICaptureTaskUpdateBegin", (*mut c_void, *mut c_void) -> i32, -1; stream, group),
    )
}

#[unsafe(no_mangle)]
/// # Safety
/// The stream must satisfy the CANN task update contract.
pub unsafe extern "C" fn aclmdlRICaptureTaskUpdateEnd(stream: *mut c_void) -> i32 {
    crate::host_args::submit_graph_update(
        stream as u64,
        false,
        || passthrough!("aclmdlRICaptureTaskUpdateEnd", (*mut c_void) -> i32, -1; stream),
    )
}

#[unsafe(no_mangle)]
/// # Safety
/// The stream and task group must satisfy the CANN task update contract.
pub unsafe extern "C" fn rtsStreamBeginTaskUpdate(stream: *mut c_void, group: *mut c_void) -> i32 {
    crate::host_args::submit_graph_update(
        stream as u64,
        true,
        || passthrough!("rtsStreamBeginTaskUpdate", (*mut c_void, *mut c_void) -> i32, -1; stream, group),
    )
}

#[unsafe(no_mangle)]
/// # Safety
/// The stream must satisfy the CANN task update contract.
pub unsafe extern "C" fn rtsStreamEndTaskUpdate(stream: *mut c_void) -> i32 {
    crate::host_args::submit_graph_update(
        stream as u64,
        false,
        || passthrough!("rtsStreamEndTaskUpdate", (*mut c_void) -> i32, -1; stream),
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn rtMalloc(devPtr: u64, size: u64, t: u32, moduleId: u16) -> u64 {
    crate::memory::allocate_virtual(devPtr, size, true, rtFree, || {
        passthrough!("rtMalloc", (u64, u64, u32, u16), devPtr, size, t, moduleId)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn rtMallocCached(devPtr: u64, size: u64, t: u32, moduleId: u16) -> u64 {
    crate::memory::allocate_virtual(devPtr, size, false, rtFree, || {
        passthrough!(
            "rtMallocCached",
            (u64, u64, u32, u16),
            devPtr,
            size,
            t,
            moduleId
        )
    })
}

/// Newer runtimes can service rtsMalloc without calling the rtMemAlloc export.
#[unsafe(no_mangle)]
pub extern "C" fn rtsMalloc(devPtr: u64, size: u64, policy: u32, flags: u32, cfg: u64) -> u64 {
    crate::memory::allocate_virtual(devPtr, size, false, rtsFree, || {
        passthrough!(
            "rtsMalloc",
            (u64, u64, u32, u32, u64),
            devPtr,
            size,
            policy,
            flags,
            cfg
        )
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn rtMemAlloc(devPtr: u64, size: u64, policy: u32, flags: u32, cfg: u64) -> u64 {
    crate::memory::allocate_virtual(devPtr, size, false, rtFree, || {
        passthrough!(
            "rtMemAlloc",
            (u64, u64, u32, u32, u64),
            devPtr,
            size,
            policy,
            flags,
            cfg
        )
    })
}

// CANN's legacy physical property begins with the memory side and logical device.
#[unsafe(no_mangle)]
pub extern "C" fn rtMallocPhysical(handle: u64, size: u64, prop: u64, flags: u64) -> u64 {
    let native = || {
        passthrough!(
            "rtMallocPhysical",
            (u64, u64, u64, u64),
            handle,
            size,
            prop,
            flags
        )
    };
    if handle == 0 || size == 0 || prop == 0 {
        return native();
    }
    let [side, device] = unsafe { std::ptr::read_unaligned(prop as *const [u32; 2]) };
    if side != 1 {
        return native();
    }
    let Some(device) = i32::try_from(device)
        .ok()
        .and_then(crate::memory::valid_device)
    else {
        return native();
    };
    crate::memory::allocate_physical(handle, size, device, true, native)
}

// CANN's runtime ABI takes the mapped VA first, then the output handle.
#[unsafe(no_mangle)]
pub extern "C" fn rtMemRetainAllocationHandle(virPtr: u64, handle: u64) -> u64 {
    crate::memory::retain_with_accounting(handle, || {
        passthrough!("rtMemRetainAllocationHandle", (u64, u64), virPtr, handle)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn rtFreePhysical(handle: u64) -> u64 {
    crate::memory::free_with_accounting(handle, AllocationKind::Physical, || {
        passthrough!("rtFreePhysical", (u64), handle)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn rtFreeWithDevSync(ptr: u64) -> u64 {
    crate::memory::free_with_accounting(ptr, AllocationKind::Virtual, || {
        passthrough!("rtFreeWithDevSync", (u64), ptr)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn rtFree(ptr: u64) -> u64 {
    crate::memory::free_with_accounting(ptr, AllocationKind::Virtual, || {
        passthrough!("rtFree", (u64), ptr)
    })
}

// CANN 8.5.2's rtsFree dispatches directly to the same one-pointer native
// implementation as rtFree; it does not pass through the rtFree export.
#[unsafe(no_mangle)]
pub extern "C" fn rtsFree(ptr: u64) -> u64 {
    crate::memory::free_with_accounting(ptr, AllocationKind::Virtual, || {
        passthrough!("rtsFree", (u64), ptr)
    })
}

#[unsafe(no_mangle)]
/// # Safety
/// The output pointers must satisfy the CANN API's writable output contract.
pub unsafe extern "C" fn rtMemGetInfoEx(
    memInfoType: u64,
    free: *mut usize,
    total: *mut usize,
) -> u64 {
    let native = || {
        passthrough!(
            "rtMemGetInfoEx",
            (u64, *mut usize, *mut usize),
            memInfoType,
            free,
            total
        )
    };
    unsafe { crate::memory::query_hbm(free, total, native) }
}

// ACL ABI from CANN 9.1 acl_rt.h; resource enums and aclError are C ints.
#[unsafe(no_mangle)]
pub extern "C" fn aclrtSetDevice(device: i32) -> i32 {
    crate::spatial::set_device(device)
}

#[unsafe(no_mangle)]
/// # Safety
/// `context` must be a valid live CANN context handle.
pub unsafe extern "C" fn aclrtSetCurrentContext(context: *mut std::ffi::c_void) -> i32 {
    unsafe { crate::spatial::set_context(context) }
}

#[unsafe(no_mangle)]
pub extern "C" fn aclrtResetDevice(device: i32) -> i32 {
    crate::spatial::reset_device(device, false)
}

#[unsafe(no_mangle)]
pub extern "C" fn aclrtResetDeviceForce(device: i32) -> i32 {
    crate::spatial::reset_device(device, true)
}

#[unsafe(no_mangle)]
pub extern "C" fn aclrtSetDeviceResLimit(device: i32, resource: i32, value: u32) -> i32 {
    crate::spatial::set_device_resource(device, resource, value)
}

#[unsafe(no_mangle)]
pub extern "C" fn aclrtResetDeviceResLimit(device: i32) -> i32 {
    crate::spatial::reset_device_resources(device)
}

#[unsafe(no_mangle)]
/// # Safety
/// `stream` must be a valid live stream for the current context, or null for the
/// default stream as permitted by CANN.
pub unsafe extern "C" fn aclrtSetStreamResLimit(
    stream: *mut std::ffi::c_void,
    resource: i32,
    value: u32,
) -> i32 {
    unsafe { crate::spatial::set_stream_resource(stream, resource, value) }
}

#[unsafe(no_mangle)]
/// # Safety
/// `stream` must be a valid live stream for the current context, or null for the
/// default stream as permitted by CANN.
pub unsafe extern "C" fn aclrtResetStreamResLimit(stream: *mut std::ffi::c_void) -> i32 {
    unsafe { crate::spatial::reset_stream_resources(stream) }
}

// Runtime-only applications must receive the same before-tiling budgets as ACL users.
#[unsafe(no_mangle)]
pub extern "C" fn rtSetDevice(device: i32) -> i32 {
    crate::spatial::runtime_selection(|| passthrough!("rtSetDevice", (i32), device) as i32)
}

#[unsafe(no_mangle)]
/// # Safety
/// `context` must be a valid live CANN context handle.
pub unsafe extern "C" fn rtCtxSetCurrent(context: *mut std::ffi::c_void) -> i32 {
    crate::spatial::runtime_selection(|| {
        passthrough!("rtCtxSetCurrent", (*mut std::ffi::c_void), context) as i32
    })
}
