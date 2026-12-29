use std::ffi::CStr;
use std::sync::atomic::AtomicPtr;

macro_rules! runtime_apis {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)+) => {$(
        /// # Safety
        /// Arguments and handles must satisfy the corresponding CANN runtime API.
        #[allow(non_snake_case)]
        pub unsafe fn $name($($arg: $ty),*) -> $ret {
            type Real = unsafe extern "C" fn($($ty),*) -> $ret;
            static REAL: AtomicPtr<libc::c_void> = AtomicPtr::new(std::ptr::null_mut());
            let name = CStr::from_bytes_with_nul(concat!(stringify!($name), "\0").as_bytes())
                .expect("static runtime symbol");
            let address = crate::dynamic::resolve_sdk_symbol(&REAL, name)
                .unwrap_or_else(|| panic!("cannot find Ascend runtime symbol: {}", name.to_string_lossy()));
            let real: Real = unsafe { std::mem::transmute(address) };
            unsafe { real($($arg),*) }
        }
    )+};
}

runtime_apis! {
    rtEventRecord(evt: u64, stm: u64) -> usize;
    rtEventElapsedTime(time_interval: *mut f32, start_event: u64, end_event: u64) -> usize;
    rtSetDevice(device: i32) -> i32;
    rtGetDevice(device: *mut i32) -> i32;
    rtGetDevicePhyIdByIndex(device: u32, physical: *mut u32) -> i32;
    rtCtxGetCurrent(context: *mut u64) -> i32;
    rtCtxSetCurrent(context: u64) -> i32;
    rtStreamGetCaptureInfo(stream: u64, status: *mut u32, model: *mut u64) -> i32;
}

const ACL_EVENT_TIME_LINE: u32 = 0x8;
const ACL_EVENT_RECORDED_STATUS_NOT_READY: i32 = 0;
const ACL_EVENT_RECORDED_STATUS_COMPLETE: i32 = 1;
const ACL_STREAM_STATUS_COMPLETE: i32 = 0;
const ACL_STREAM_STATUS_NOT_READY: i32 = 1;
const ACL_STREAM_PERSISTENT: u32 = 0x04;
const ACL_STREAM_CPU_SCHEDULE: u32 = 0x10;
const ACL_STREAM_DEVICE_USE_ONLY: u32 = 0x20;

/// # Safety
/// The caller must have bound the context that owns the stream on this thread.
pub unsafe fn current_default_stream() -> Option<u64> {
    type Real = unsafe extern "C" fn(*mut u64) -> i32;
    static REAL: AtomicPtr<libc::c_void> = AtomicPtr::new(std::ptr::null_mut());
    let address = crate::dynamic::resolve_sdk_symbol(&REAL, c"aclrtCtxGetCurrentDefaultStream")?;
    let real: Real = unsafe { std::mem::transmute(address) };
    let mut stream = 0;
    (unsafe { real(&mut stream) } == 0 && stream != 0).then_some(stream)
}

/// # Safety
/// The output must point to writable storage for an event in the calling thread's current context.
pub unsafe fn create_measurement_event(event: *mut u64) -> i32 {
    type Real = unsafe extern "C" fn(*mut u64, u32) -> i32;
    static REAL: AtomicPtr<libc::c_void> = AtomicPtr::new(std::ptr::null_mut());
    let Some(address) = crate::dynamic::resolve_sdk_symbol(&REAL, c"aclrtCreateEventExWithFlag")
    else {
        return libc::ENOSYS;
    };
    let real: Real = unsafe { std::mem::transmute(address) };
    unsafe { real(event, ACL_EVENT_TIME_LINE) }
}

/// # Safety
/// The event must have been recorded successfully in the calling thread's current context.
pub unsafe fn query_event_status(event: u64) -> Result<bool, i32> {
    type Real = unsafe extern "C" fn(u64, *mut i32) -> i32;
    static REAL: AtomicPtr<libc::c_void> = AtomicPtr::new(std::ptr::null_mut());
    let Some(address) = crate::dynamic::resolve_sdk_symbol(&REAL, c"aclrtQueryEventStatus") else {
        return Err(libc::ENOSYS);
    };
    let real: Real = unsafe { std::mem::transmute(address) };
    let mut status = ACL_EVENT_RECORDED_STATUS_NOT_READY;
    match unsafe { real(event, &mut status) } {
        0 if status == ACL_EVENT_RECORDED_STATUS_COMPLETE => Ok(true),
        0 if status == ACL_EVENT_RECORDED_STATUS_NOT_READY => Ok(false),
        0 => Err(libc::EINVAL),
        code => Err(code),
    }
}

/// # Safety
/// The event must be complete and belong to the calling thread's current context.
pub unsafe fn sync_timing_event(event: u64, timeout_ms: i32) -> i32 {
    type Real = unsafe extern "C" fn(u64, i32) -> i32;
    static REAL: AtomicPtr<libc::c_void> = AtomicPtr::new(std::ptr::null_mut());
    let Some(address) =
        crate::dynamic::resolve_sdk_symbol(&REAL, c"aclrtSynchronizeEventWithTimeout")
    else {
        return libc::ENOSYS;
    };
    let real: Real = unsafe { std::mem::transmute(address) };
    unsafe { real(event, timeout_ms) }
}

/// # Safety
/// The stream must be live and belong to the calling thread's current context.
pub unsafe fn query_stream_status(stream: u64) -> Result<bool, i32> {
    type Flags = unsafe extern "C" fn(u64, *mut u32) -> i32;
    type Query = unsafe extern "C" fn(u64, *mut i32) -> i32;
    static FLAGS: AtomicPtr<libc::c_void> = AtomicPtr::new(std::ptr::null_mut());
    static QUERY: AtomicPtr<libc::c_void> = AtomicPtr::new(std::ptr::null_mut());
    let flags =
        crate::dynamic::resolve_sdk_symbol(&FLAGS, c"aclrtStreamGetFlags").ok_or(libc::ENOSYS)?;
    let query =
        crate::dynamic::resolve_sdk_symbol(&QUERY, c"aclrtStreamQuery").ok_or(libc::ENOSYS)?;
    let flags: Flags = unsafe { std::mem::transmute(flags) };
    let query: Query = unsafe { std::mem::transmute(query) };
    let mut mask = u32::MAX;
    let rc = unsafe { flags(stream, &mut mask) };
    if rc != 0 {
        return Err(rc);
    }
    if mask & (ACL_STREAM_PERSISTENT | ACL_STREAM_CPU_SCHEDULE | ACL_STREAM_DEVICE_USE_ONLY) != 0 {
        return Err(libc::ENOTSUP);
    }
    let mut status = ACL_STREAM_STATUS_NOT_READY;
    match unsafe { query(stream, &mut status) } {
        0 if status == ACL_STREAM_STATUS_COMPLETE => Ok(true),
        0 if status == ACL_STREAM_STATUS_NOT_READY => Ok(false),
        0 => Err(libc::EINVAL),
        code => Err(code),
    }
}

/// # Safety
/// The event must be complete and belong to the calling thread's current context.
pub unsafe fn event_timestamp(event: u64) -> Option<u64> {
    type Real = unsafe extern "C" fn(u64, *mut u64) -> i32;
    static REAL: AtomicPtr<libc::c_void> = AtomicPtr::new(std::ptr::null_mut());
    let address = crate::dynamic::resolve_sdk_symbol(&REAL, c"aclrtEventGetTimestamp")?;
    let real: Real = unsafe { std::mem::transmute(address) };
    let mut timestamp = 0;
    (unsafe { real(event, &mut timestamp) } == 0).then_some(timestamp)
}

// RT ERROR CODE
pub const RT_ERROR_NONE: u64 = 0;
pub const RT_ERROR_MEMORY_ALLOCATION: u64 = 207001;
