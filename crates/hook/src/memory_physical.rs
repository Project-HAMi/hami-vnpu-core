//! The RTS physical allocator can allocate backing on a configured logical card.

#![allow(non_snake_case)]

use limiter::worker::AllocationKind;

#[unsafe(no_mangle)]
pub extern "C" fn rtsMemMallocPhysical(handle: u64, size: u64, policy: u32, cfg: u64) -> u64 {
    let native = || {
        passthrough!(
            "rtsMemMallocPhysical",
            (u64, u64, u32, u64),
            handle,
            size,
            policy,
            cfg
        )
    };
    if handle == 0 || size == 0 {
        return native();
    }
    let target = match unsafe { crate::memory::configured_device(cfg) } {
        Ok(device) => device.or_else(crate::memory::current_device),
        Err(()) => None,
    };
    let Some(target) = target else {
        return native();
    };
    crate::memory::allocate_physical(handle, size, target, false, native)
}

/// RTS receives the address of a handle and can clear it on success.
#[unsafe(no_mangle)]
pub extern "C" fn rtsMemFreePhysical(handle: u64) -> u64 {
    let native = || passthrough!("rtsMemFreePhysical", (u64), handle);
    if handle == 0 || !limiter::config::vnpu_configuration_requested() {
        return native();
    }
    let value = unsafe { std::ptr::read_unaligned(handle as *const u64) };
    crate::memory::free_with_accounting(value, AllocationKind::Physical, native)
}
