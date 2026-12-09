//! Ascend libraries are optional until an intercepted NPU call actually needs them.

use std::ffi::{CStr, c_void};
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, Ordering};

// ---------------------------------------------------------------------------
// Local ELF64 / dl_phdr FFI declarations.
//
// The `libc` crate does not expose `dl_iterate_phdr`, `dl_phdr_info`, or the
// ELF64 `Sym`/`Dyn`/`Phdr` types on `aarch64-unknown-linux-gnu` (only on
// l4re/android/fuchsia/...). Declare them locally with `#[repr(C)]` so the
// raw-dlsym bootstrap below does not depend on crate features that may not
// exist for a given target. The 64-bit ELF ABI is identical on aarch64/x86_64.
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct Elf64Phdr {
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_paddr: u64,
    p_filesz: u64,
    p_memsz: u64,
    p_align: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Elf64Dyn {
    d_tag: i64,
    d_val: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Elf64Sym {
    st_name: u32,
    st_info: u8,
    st_other: u8,
    st_shndx: u16,
    st_value: u64,
    st_size: u64,
}

type Elf64Addr = u64;
type Elf64Half = u16;
type Elf64Word = u32;

const PT_DYNAMIC: u32 = 2;
const DT_NULL: i64 = 0;
const DT_HASH: i64 = 4;
const DT_STRTAB: i64 = 5;
const DT_SYMTAB: i64 = 6;
const DT_SYMENT: i64 = 11;
const STT_FUNC: u8 = 2;

#[inline]
fn elf64_st_type(info: u8) -> u8 {
    info & 0xf
}

#[repr(C)]
struct DlPhdrInfo {
    dlpi_addr: Elf64Addr,
    dlpi_name: *const libc::c_char,
    dlpi_phdr: *const Elf64Phdr,
    dlpi_phnum: Elf64Half,
    dlpi_adds: u64,
    dlpi_subs: u64,
    dlpi_tls_modid: usize,
    dlpi_tls_data: *mut c_void,
}

type DlIteratePhdrCallback =
    unsafe extern "C" fn(*mut DlPhdrInfo, libc::size_t, *mut c_void) -> libc::c_int;

unsafe extern "C" {
    fn dl_iterate_phdr(callback: Option<DlIteratePhdrCallback>, data: *mut c_void) -> libc::c_int;
}

// `link_map` for dlinfo(RTLD_DI_LINKMAP): we only read `l_name`, but the full
// struct layout matters for the pointer we receive from the loader. The fields
// before `l_name` are identical across glibc/musl on the 64-bit ELF ABI.
#[repr(C)]
pub struct LinkMap {
    l_addr: *const c_void,
    pub l_name: *const libc::c_char,
    l_ld: *const Elf64Dyn,
    l_next: *mut LinkMap,
    l_prev: *mut LinkMap,
}

// ---------------------------------------------------------------------------

struct Library {
    name: &'static CStr,
    handle: AtomicPtr<c_void>,
}

impl Library {
    const fn new(name: &'static CStr) -> Self {
        Self {
            name,
            handle: AtomicPtr::new(ptr::null_mut()),
        }
    }

    fn symbol(&self, name: &CStr) -> Option<*mut c_void> {
        let mut handle = self.handle.load(Ordering::Acquire);
        if handle.is_null() {
            let opened =
                unsafe { libc::dlopen(self.name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if opened.is_null() {
                return None;
            }
            handle = match self.handle.compare_exchange(
                ptr::null_mut(),
                opened,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => opened,
                Err(existing) => {
                    unsafe { libc::dlclose(opened) };
                    existing
                }
            };
        }
        // Use the resolved raw dlsym so that the caller (libvnpu itself) never
        // recurses through its own exported `dlsym` hook.
        // Safety: handle is a valid dlopen handle; name is a NUL-terminated CStr.
        let address = unsafe { raw_dlsym_lookup(handle, name.as_ptr()) };
        (!address.is_null()).then_some(address)
    }
}

static RUNTIME: Library = Library::new(c"libruntime.so");
static ACL: Library = Library::new(c"libascendcl.so");

/// Prefer the application's backend, including fake backends used by CPU tests.
/// An explicit local handle also supports SDKs loaded with `RTLD_LOCAL`.
pub fn sdk_symbol(name: &CStr) -> Option<*mut c_void> {
    // Use the raw (non-interposed) dlsym, not the exposed `libc::dlsym` symbol,
    // so hook-side `passthrough!` resolution cannot recurse into our hook.
    // Safety: RTLD_NEXT with a valid NUL-terminated symbol name.
    let address = unsafe { raw_dlsym_lookup(libc::RTLD_NEXT, name.as_ptr()) };
    if !address.is_null() {
        return Some(address);
    }
    if name.to_bytes().starts_with(b"acl") {
        ACL.symbol(name)
    } else {
        RUNTIME.symbol(name)
    }
}

/// Take a reference to the actual backend before caching one of its addresses.
/// `RTLD_NEXT` itself does not keep an application's dlopen handle alive.
fn retain_symbol_library(address: *mut c_void) -> *mut c_void {
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    if unsafe { libc::dladdr(address, &mut info) } == 0 || info.dli_fname.is_null() {
        return ptr::null_mut();
    }
    // NOLOAD avoids initializing another SDK or selecting a different backend.
    // A main-executable symbol needs no extra reference and may return null here.
    unsafe {
        libc::dlopen(
            info.dli_fname,
            libc::RTLD_LAZY | libc::RTLD_LOCAL | libc::RTLD_NOLOAD,
        )
    }
}

fn cached_symbol(
    cache: &AtomicPtr<c_void>,
    resolve: impl FnOnce() -> Option<*mut c_void>,
) -> Option<*mut c_void> {
    let address = cache.load(Ordering::Acquire);
    if !address.is_null() {
        return Some(address);
    }
    // Do not cache a miss: a later dlopen can make an optional symbol available.
    let address = resolve()?;
    let retained = retain_symbol_library(address);
    Some(
        match cache.compare_exchange(
            ptr::null_mut(),
            address,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => address,
            Err(existing) => {
                if !retained.is_null() {
                    unsafe { libc::dlclose(retained) };
                }
                existing
            }
        },
    )
}

/// Cache successful SDK lookups and retain their backend for the process lifetime.
/// Retry a missing backend on the next call.
pub fn resolve_sdk_symbol(cache: &AtomicPtr<c_void>, name: &CStr) -> Option<*mut c_void> {
    cached_symbol(cache, || sdk_symbol(name))
}

// ---------------------------------------------------------------------------
// Raw dlsym acquisition (recursion-safe).
//
// libvnpu exports its own `dlsym` to redirect explicit-handle lookups (used by
// torch_npu) to the hook wrappers. A naive `dlsym(RTLD_NEXT, "dlsym")` inside
// the hook recurses into itself on glibc: the `dlsym` symbol reference resolves
// to libvnpu's own exported definition, so every bootstrap call re-enters the
// hook until the stack overflows.
//
// To break the cycle we resolve the *real* libc `dlsym` address by walking the
// loaded library list via `dl_iterate_phdr` and parsing libc's ELF dynamic
// symbol table by hand. `dl_iterate_phdr` is a symbol we never intercept, so
// this lookup is guaranteed non-recursive.
// ---------------------------------------------------------------------------

type DlsymFn = unsafe extern "C" fn(*mut c_void, *const libc::c_char) -> *mut c_void;

static REAL_DLSYM: OnceLock<Option<DlsymFn>> = OnceLock::new();

/// Resolve the genuine libc `dlsym` once, caching the result.
fn real_dlsym_fn() -> Option<DlsymFn> {
    *REAL_DLSYM.get_or_init(|| {
        let mut found: *mut c_void = ptr::null_mut();
        // Safety: dl_iterate_phdr is not hooked and runs in the loader; the
        // callback only reads mapped ELF headers that are valid for the life of
        // the mapping. We never touch the `dlsym` symbol here.
        unsafe {
            dl_iterate_phdr(
                Some(libc_dlsym_finder),
                &mut found as *mut *mut c_void as *mut c_void,
            );
        }
        if found.is_null() {
            None
        } else {
            Some(unsafe { std::mem::transmute::<*mut c_void, DlsymFn>(found) })
        }
    })
}

unsafe extern "C" fn libc_dlsym_finder(
    info: *mut DlPhdrInfo,
    _size: libc::size_t,
    data: *mut c_void,
) -> libc::c_int {
    // Safety: info points to a loader-populated struct valid for the callback.
    let info = unsafe { &*info };
    let name_ptr = info.dlpi_name;
    if name_ptr.is_null() {
        return 0;
    }
    let bytes = unsafe { CStr::from_ptr(name_ptr) };
    let path = bytes.to_bytes();
    // Match libc.so.6 / libc-2.xx. Skip ld-linux (the dynamic linker exports a
    // private dlsym that is not the stable GLIBC_2.34 ABI callers expect).
    let is_libc = path.ends_with(b"libc.so.6")
        || (path.contains(&b'/') && {
            let tail = path.rsplit(|b| *b == b'/').next().unwrap_or(path);
            tail.starts_with(b"libc-") && tail.ends_with(b".so")
        });
    if !is_libc {
        return 0;
    }

    let base = info.dlpi_addr as *const u8;
    let phdr = info.dlpi_phdr;
    let phnum = info.dlpi_phnum as usize;
    if phdr.is_null() || phnum == 0 {
        return 0;
    }

    // Find PT_DYNAMIC, then DT_SYMTAB / DT_STRTAB / DT_HASH (count source).
    let mut symtab: *const Elf64Sym = ptr::null();
    let mut strtab: *const libc::c_char = ptr::null();
    let mut hash: *const Elf64Word = ptr::null();
    let mut syment: u64 = std::mem::size_of::<Elf64Sym>() as u64;
    for i in 0..phnum {
        let ph = unsafe { &*phdr.add(i) };
        if ph.p_type != PT_DYNAMIC {
            continue;
        }
        let dyn_start = unsafe { base.add(ph.p_vaddr as usize) as *const Elf64Dyn };
        let mut d = dyn_start;
        while unsafe { (*d).d_tag } != DT_NULL {
            let tag = unsafe { (*d).d_tag };
            // For DT_SYMTAB/DT_STRTAB/DT_HASH glibc stores an absolute address
            // (the value already includes the load bias); use it directly.
            let val = unsafe { (*d).d_val } as *const u8;
            match tag {
                DT_SYMTAB => symtab = val as *const Elf64Sym,
                DT_STRTAB => strtab = val as *const libc::c_char,
                DT_HASH => hash = val as *const Elf64Word,
                DT_SYMENT => syment = unsafe { (*d).d_val },
                _ => {}
            }
            d = unsafe { d.add(1) };
        }
        break;
    }
    if symtab.is_null() || strtab.is_null() {
        return 0;
    }

    // Validate syment so we never read past the table; DT_HASH gives the exact
    // symbol count. The DT_HASH layout is [nbucket, nchain, buckets..., chain..]
    // and nchain == number of symbols.
    if syment == 0 || syment > 256 {
        return 0;
    }
    let nsym = if !hash.is_null() {
        unsafe { *hash.add(1) as usize }
    } else {
        // Conservative fallback for GNU_HASH-only libs (libc always has DT_HASH,
        // but stay safe). Bound the scan; libc.so.6 has a few thousand symbols.
        8192
    };

    let target: &[u8] = b"dlsym";
    let vol: *mut *mut c_void = data as *mut *mut c_void;
    for i in 0..nsym {
        // glibc DT_STRTAB is an absolute address; our pointer is already biased.
        let s = unsafe { &*symtab.add(i) };
        if s.st_value == 0 || elf64_st_type(s.st_info) != STT_FUNC {
            continue;
        }
        let sym_name = unsafe { strtab.add(s.st_name as usize) };
        // Compare "dlsym\0" without allocating.
        let mut k = 0usize;
        loop {
            let ch = unsafe { *sym_name.add(k) };
            if k < target.len() {
                if ch != target[k] {
                    break;
                }
                k += 1;
                continue;
            }
            // target exhausted; require a NUL terminator for an exact match.
            if ch == 0 {
                let addr = unsafe { base.add(s.st_value as usize) };
                unsafe { *vol = addr as *mut c_void };
                return 1;
            }
            break;
        }
    }
    0
}

/// Resolve a symbol using the genuine libc `dlsym`, never our hook.
///
/// This is the only entry point used by libvnpu's own `passthrough!` paths and
/// `Library::symbol`, so even after we export `dlsym`, internal resolution
/// cannot recurse. `handle` may be `RTLD_NEXT`/`RTLD_DEFAULT`.
///
/// # Safety
/// `handle` must be a valid `dlopen` handle or `RTLD_NEXT`/`RTLD_DEFAULT`, and
/// `symbol` must be a NUL-terminated C string.
pub unsafe fn raw_dlsym_lookup(handle: *mut c_void, symbol: *const libc::c_char) -> *mut c_void {
    if let Some(f) = real_dlsym_fn() {
        // Safety: the genuine libc dlsym with an arbitrary handle/symbol.
        unsafe { f(handle, symbol) }
    } else {
        // Last resort: if ELF resolution failed, fall back to the libc symbol
        // directly. This is safe when no `dlsym` hook is exported (e.g. tests
        // that link the limiter as a static rlib), and only risky in the live
        // preload path, which we never reach because libc is always mapped
        // before the hook runs.
        unsafe { libc::dlsym(handle, symbol) }
    }
}

// `LinkMap` is shared by the hook crate's handle-classification helper; re-export
// the type so it does not need its own (divergent) declaration.
