//! Route explicit AscendCL memory lookups through the same hooks as linked calls.

use std::arch::naked_asm;
use std::ffi::{CStr, c_char, c_void};
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

use limiter::dynamic::native_dlsym;

pub(crate) struct Binding {
    pub linked: *mut c_void,
    pub explicit: *mut c_void,
    pub cache: &'static AtomicPtr<c_void>,
}

/// Public prefix of glibc's link_map returned by RTLD_DI_LINKMAP.
#[repr(C)]
struct LinkMap {
    address: usize,
    name: *const c_char,
}

fn is_ascendcl(path: &[u8]) -> bool {
    let file = path.rsplit(|&b| b == b'/').next().unwrap_or_default();
    file == b"libascendcl.so"
        || file
            .strip_prefix(b"libascendcl.so.")
            .is_some_and(|version| {
                version
                    .split(|&b| b == b'.')
                    .all(|part| !part.is_empty() && part.iter().all(u8::is_ascii_digit))
            })
}

unsafe fn ascendcl_path(handle: *mut c_void) -> Option<*const c_char> {
    let mut map: *mut LinkMap = ptr::null_mut();
    if unsafe { libc::dlinfo(handle, libc::RTLD_DI_LINKMAP, (&raw mut map).cast()) } != 0
        || map.is_null()
    {
        return None;
    }
    let path = unsafe { (*map).name };
    if path.is_null() || !is_ascendcl(unsafe { CStr::from_ptr(path) }.to_bytes()) {
        return None;
    }
    let mut namespace = libc::LM_ID_BASE;
    if unsafe { libc::dlinfo(handle, libc::RTLD_DI_LMID, (&raw mut namespace).cast()) } != 0
        || namespace != libc::LM_ID_BASE
    {
        return None;
    }
    Some(path)
}

/// Keep an RTLD_LOCAL backend alive while its address is cached by the hook.
unsafe fn bind_acl(
    handle: *mut c_void,
    path: *const c_char,
    cache: &AtomicPtr<c_void>,
    address: *mut c_void,
) -> bool {
    let current = cache.load(Ordering::Acquire);
    if !current.is_null() {
        return current == address;
    }
    let retained = unsafe { libc::dlopen(path, libc::RTLD_NOLOAD | libc::RTLD_LAZY) };
    if retained.is_null() {
        return false;
    }
    if retained == handle
        && cache
            .compare_exchange(
                ptr::null_mut(),
                address,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    {
        return true;
    }
    unsafe { libc::dlclose(retained) };
    cache.load(Ordering::Acquire) == address
}

unsafe extern "C" fn explicit(handle: *mut c_void, symbol: *const c_char) -> *mut c_void {
    let address = unsafe { native_dlsym()(handle, symbol) };
    if address.is_null() {
        return address;
    }
    let name = unsafe { CStr::from_ptr(symbol) };
    let Some(binding) = crate::memory_acl::binding(name.to_bytes()) else {
        return address;
    };
    if address == binding.linked || !limiter::config::vnpu_configuration_requested() {
        return address;
    }
    let Some(path) = (unsafe { ascendcl_path(handle) }) else {
        return address;
    };
    if unsafe { bind_acl(handle, path, binding.cache, address) } {
        return binding.explicit;
    }
    address
}

/// Tail-call glibc for RTLD_DEFAULT and RTLD_NEXT so its caller-based lookup scope is unchanged.
///
/// # Safety
/// The caller must supply a valid dlsym handle and a NUL-terminated symbol name.
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void {
    #[cfg(target_arch = "aarch64")]
    naked_asm!(
        "bti c",
        "cmn x0, #1",
        "b.eq 2f",
        "cbnz x0, {explicit}",
        "2:",
        "stp x0, x1, [sp, #-32]!",
        "str x30, [sp, #16]",
        "bl {resolve}",
        "mov x16, x0",
        "ldr x30, [sp, #16]",
        "ldp x0, x1, [sp], #32",
        "br x16",
        resolve = sym native_dlsym,
        explicit = sym explicit,
    );
    #[cfg(target_arch = "x86_64")]
    naked_asm!(
        "endbr64",
        "cmp rdi, -1",
        "je 2f",
        "test rdi, rdi",
        "jnz {explicit}",
        "2:",
        "push rdi",
        "push rsi",
        "sub rsp, 8",
        "call {resolve}",
        "add rsp, 8",
        "pop rsi",
        "pop rdi",
        "jmp rax",
        resolve = sym native_dlsym,
        explicit = sym explicit,
    );
}
