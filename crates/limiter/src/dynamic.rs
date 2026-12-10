//! Ascend libraries are optional until an intercepted NPU call actually needs them.

use std::ffi::{CStr, c_void};
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, Ordering};

// Minimal ELF64 declarations needed by the raw-dlsym bootstrap. The `libc`
// crate does not expose these on all Linux targets; the ABI is the same on
// aarch64 and x86_64.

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

// Prefix of glibc/musl `link_map` needed by `dlinfo(RTLD_DI_LINKMAP)`.
#[repr(C)]
pub struct LinkMap {
    l_addr: *const c_void,
    pub l_name: *const libc::c_char,
    l_ld: *const Elf64Dyn,
    l_next: *mut LinkMap,
    l_prev: *mut LinkMap,
}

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
        // Bypass the exported hook to avoid resolving libvnpu through itself.
        let address = unsafe { raw_dlsym_lookup(handle, name.as_ptr()) };
        (!address.is_null()).then_some(address)
    }
}

static RUNTIME: Library = Library::new(c"libruntime.so");
static ACL: Library = Library::new(c"libascendcl.so");

/// Prefer the application's backend, including fake backends used by CPU tests.
/// An explicit local handle also supports SDKs loaded with `RTLD_LOCAL`.
pub fn sdk_symbol(name: &CStr) -> Option<*mut c_void> {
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

// Resolve libc's `dlsym` without calling the interposed symbol. `dl_iterate_phdr`
// is never hooked, so walking libc's ELF symbol table is recursion-safe.

type DlsymFn = unsafe extern "C" fn(*mut c_void, *const libc::c_char) -> *mut c_void;

static REAL_DLSYM: OnceLock<Option<DlsymFn>> = OnceLock::new();

/// Resolve the genuine libc `dlsym` once, caching the result.
fn real_dlsym_fn() -> Option<DlsymFn> {
    *REAL_DLSYM.get_or_init(|| {
        let mut found: *mut c_void = ptr::null_mut();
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
    let info = unsafe { &*info };
    let name_ptr = info.dlpi_name;
    if name_ptr.is_null() {
        return 0;
    }
    let bytes = unsafe { CStr::from_ptr(name_ptr) };
    let path = bytes.to_bytes();
    // Skip ld-linux: its private `dlsym` is not the stable libc ABI.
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

    // DT_HASH stores the symbol count in its second word (nchain).
    if syment == 0 || syment > 256 {
        return 0;
    }
    let nsym = if !hash.is_null() {
        unsafe { *hash.add(1) as usize }
    } else {
        // Bounded fallback for GNU_HASH-only libc builds.
        8192
    };

    let target: &[u8] = b"dlsym";
    let vol: *mut *mut c_void = data as *mut *mut c_void;
    for i in 0..nsym {
        let s = unsafe { &*symtab.add(i) };
        if s.st_value == 0 || elf64_st_type(s.st_info) != STT_FUNC {
            continue;
        }
        let sym_name = unsafe { CStr::from_ptr(strtab.add(s.st_name as usize)) };
        if sym_name.to_bytes() == target {
            let addr = unsafe { base.add(s.st_value as usize) };
            unsafe { *vol = addr as *mut c_void };
            return 1;
        }
    }
    0
}

/// Resolve a symbol using libc's real `dlsym`, never our hook.
///
/// # Safety
/// `handle` must be a valid `dlopen` handle or `RTLD_NEXT`/`RTLD_DEFAULT`, and
/// `symbol` must be a NUL-terminated C string.
pub unsafe fn raw_dlsym_lookup(handle: *mut c_void, symbol: *const libc::c_char) -> *mut c_void {
    if let Some(f) = real_dlsym_fn() {
        unsafe { f(handle, symbol) }
    } else {
        // Only reached when the ELF lookup failed (for example in static tests).
        unsafe { libc::dlsym(handle, symbol) }
    }
}
