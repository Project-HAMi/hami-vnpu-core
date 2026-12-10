//! Interpose `dlsym` so explicit `libascendcl.so` lookups (notably from
//! torch_npu) resolve to libvnpu's accounting wrappers. Internal resolution
//! uses `limiter::dynamic::raw_dlsym_lookup` to avoid recursing into this hook.

use std::ffi::{CStr, c_void};
use std::ptr;

use limiter::dynamic;

/// Allocation/free/query entry points that affect HBM accounting.
const HOOKED_SYMBOLS: &[&[u8]] = &[
    b"aclrtMalloc\0",
    b"aclrtMallocAlign32\0",
    b"aclrtMallocCached\0",
    b"aclrtMallocWithCfg\0",
    b"aclrtMallocForTaskScheduler\0",
    b"aclrtMallocPhysical\0",
    b"aclrtFree\0",
    b"aclrtFreeWithDevSync\0",
    b"aclrtFreePhysical\0",
    b"aclrtMemRetainAllocationHandle\0",
    b"aclrtGetMemInfo\0",
];

/// Return the wrapper for an intercepted symbol, or `None` if it is not exported.
fn hooked_address(name: &CStr) -> Option<*mut c_void> {
    let bytes = name.to_bytes_with_nul();
    Some(match bytes {
        b"aclrtMalloc\0" => crate::memory_acl::aclrtMalloc as *mut c_void,
        b"aclrtMallocAlign32\0" => crate::memory_acl::aclrtMallocAlign32 as *mut c_void,
        b"aclrtMallocCached\0" => crate::memory_acl::aclrtMallocCached as *mut c_void,
        b"aclrtMallocWithCfg\0" => crate::memory_acl::aclrtMallocWithCfg as *mut c_void,
        b"aclrtMallocForTaskScheduler\0" => {
            crate::memory_acl::aclrtMallocForTaskScheduler as *mut c_void
        }
        b"aclrtMallocPhysical\0" => crate::memory_acl::aclrtMallocPhysical as *mut c_void,
        b"aclrtFree\0" => crate::memory_acl::aclrtFree as *mut c_void,
        b"aclrtFreeWithDevSync\0" => crate::memory_acl::aclrtFreeWithDevSync as *mut c_void,
        b"aclrtFreePhysical\0" => crate::memory_acl::aclrtFreePhysical as *mut c_void,
        b"aclrtMemRetainAllocationHandle\0" => {
            crate::memory_acl::aclrtMemRetainAllocationHandle as *mut c_void
        }
        b"aclrtGetMemInfo\0" => crate::memory_acl::aclrtGetMemInfo as *mut c_void,
        _ => return None,
    })
}

/// Test whether `handle` names `libascendcl.so`; failures are treated as false.
fn handle_is_ascendcl(handle: *mut c_void) -> bool {
    if handle.is_null() || handle == libc::RTLD_NEXT.cast() || handle == libc::RTLD_DEFAULT.cast() {
        return false;
    }
    let mut lm: *mut limiter::dynamic::LinkMap = ptr::null_mut();
    if unsafe {
        libc::dlinfo(
            handle,
            libc::RTLD_DI_LINKMAP,
            &mut lm as *mut _ as *mut c_void,
        )
    } != 0
        || lm.is_null()
    {
        return false;
    }
    let name_ptr = unsafe { (*lm).l_name };
    if name_ptr.is_null() {
        return false;
    }
    let name = unsafe { CStr::from_ptr(name_ptr) };
    let path = name.to_bytes();
    let basename = path.rsplit(|byte| *byte == b'/').next().unwrap_or(path);
    basename == b"libascendcl.so" || basename.starts_with(b"libascendcl.so.")
}

#[inline]
fn is_hooked_symbol(name: &CStr) -> bool {
    let bytes = name.to_bytes_with_nul();
    HOOKED_SYMBOLS.contains(&bytes)
}

/// Redirect whitelisted symbols resolved from a `libascendcl.so` handle.
///
/// # Safety
/// Follows the libc `dlsym` contract: `handle` is a valid handle or
/// `RTLD_NEXT`/`RTLD_DEFAULT`, and `symbol` is a NUL-terminated string or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dlsym(handle: *mut c_void, symbol: *const libc::c_char) -> *mut c_void {
    let raw = dynamic::raw_dlsym_lookup;

    if !limiter::config::vnpu_configuration_requested() {
        return unsafe { raw(handle, symbol) };
    }

    if symbol.is_null() {
        return unsafe { raw(handle, symbol) };
    }
    let name = unsafe { CStr::from_ptr(symbol) };

    if !is_hooked_symbol(name) {
        return unsafe { raw(handle, symbol) };
    }

    if !handle_is_ascendcl(handle) {
        return unsafe { raw(handle, symbol) };
    }

    let Some(address) = hooked_address(name) else {
        return unsafe { raw(handle, symbol) };
    };

    // Do not substitute a wrapper for a symbol this CANN version lacks.
    let native = unsafe { raw(handle, symbol) };
    if native.is_null() {
        return native;
    }

    address
}
