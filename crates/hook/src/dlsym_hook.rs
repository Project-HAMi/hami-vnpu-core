//! Interpose `dlsym` so that explicit-handle lookups performed by torch_npu
//! (which `dlopen("libascendcl.so", RTLD_LOCAL)` and then `dlsym(handle, ...)`)
//! resolve to the libvnpu hook wrappers instead of the native CANN symbols.
//!
//! The native `dlsym` used for hook-internal `passthrough!` resolution is
//! obtained *without* going through this symbol: see
//! `limiter::dynamic::raw_dlsym_lookup`, which hand-walks libc's ELF symbol
//! table via `dl_iterate_phdr`. That breaks the recursion that a naive
//! `dlsym(RTLD_NEXT, "dlsym")` would cause (the internal `dlsym` reference is
//! bound to this very export on glibc).

use std::ffi::{CStr, c_void};
use std::ptr;

use limiter::dynamic;

/// Symbols we redirect when resolved from an explicit libascendcl handle.
/// Kept minimal: only allocation/free/query entry points that affect HBM
/// accounting. Each entry is NUL-terminated for direct byte comparison.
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

/// Return the hook wrapper address for an intercepted symbol, or `None` for
/// symbols this crate does not export. The functions referenced here are the
/// `#[no_mangle] pub extern "C"` wrappers in `memory_acl`.
fn hooked_address(name: &CStr) -> Option<*mut c_void> {
    let bytes = name.to_bytes_with_nul();
    // Each wrapper has a fixed native ABI; erasing the pointer to `*mut c_void`
    // is sound because callers invoke it with the matching CANN signature.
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

/// Best-effort test whether `handle` names `libascendcl.so`. Uses
/// `dlinfo(RTLD_DI_LINKMAP)` to read the link-map name, which is reliable for
/// handles returned by `dlopen`. On any failure we conservatively return
/// `false` (prefer a missed redirect over a wrong one).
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
    // `l_name` carries the full path of the mapped object, so classify by
    // basename only: a directory or fixture whose name merely contains
    // `libascendcl` must not turn an unrelated handle into an ACL handle.
    let path = name.to_bytes();
    let basename = path.rsplit(|byte| *byte == b'/').next().unwrap_or(path);
    basename == b"libascendcl.so" || basename.starts_with(b"libascendcl.so.")
}

#[inline]
fn is_hooked_symbol(name: &CStr) -> bool {
    let bytes = name.to_bytes_with_nul();
    HOOKED_SYMBOLS.contains(&bytes)
}

/// The exported `dlsym` interposition. Only acts when libvnpu was requested
/// for this process (device-plugin injected `NPU_MEMORY_LIMIT_MB` etc.), the
/// caller is resolving a whitelisted allocation symbol from a libascendcl
/// handle, and that handle really exports the symbol. Everything else passes
/// through to the genuine libc `dlsym`.
///
/// # Safety
/// The `handle` must be a valid `dlopen` handle or `RTLD_NEXT`/`RTLD_DEFAULT`,
/// and `symbol` must be a NUL-terminated C string (or null). Matches the libc
/// `dlsym` contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dlsym(handle: *mut c_void, symbol: *const libc::c_char) -> *mut c_void {
    let raw = dynamic::raw_dlsym_lookup;

    // No configuration requested (plain preload without vnpu env): pass through
    // untouched so unrelated processes are unaffected.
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

    // Only redirect entry points the SDK actually exports. Returning a wrapper
    // for an API the loaded CANN predates would turn the caller's "symbol
    // absent, fall back" path into a fatal `passthrough!` failure once the
    // wrapper runs; preserve the native NULL result instead.
    let native = unsafe { raw(handle, symbol) };
    if native.is_null() {
        return native;
    }

    // The wrapper cannot see this handle: `passthrough!` resolves the symbol on
    // its own, so a caller that selected a different backend than the globally
    // resolved one would have its allocation dispatched to the wrong library.
    // Hand those callers their own symbol and keep accounting inactive for it.
    if dynamic::sdk_symbol(name) != Some(native) {
        return native;
    }

    address
}
