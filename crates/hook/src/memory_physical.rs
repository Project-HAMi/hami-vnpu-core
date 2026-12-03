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
    crate::memory::allocate_on_device(
        handle,
        size,
        target,
        AllocationKind::Physical,
        false,
        native,
    )
}
