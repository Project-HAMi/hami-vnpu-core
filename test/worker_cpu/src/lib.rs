#![allow(dead_code, non_snake_case)]
mod wait_observer;
mod token_observer;
extern crate self as limiter;
#[path = "../../../crates/limiter/src/dynamic.rs"]
pub mod dynamic;
#[macro_export]
macro_rules! check_rts { ($call:expr) => {{ ($call) as u32 }}; }
macro_rules! passthrough {
    ($name:literal, ($($kind:ty),*) -> $ret:ty, $fallback:expr; $($arg:expr),*) => {
        crate::native($name, &[$($arg as u64),*]) as $ret
    };
    ($name:literal, ($($kind:ty),*), $($arg:expr),*) => {
        crate::native($name, &[$($arg as u64),*])
    };
}
include!(concat!(env!("OUT_DIR"), "/source.rs"));
pub mod shmem { include!(concat!(env!("OUT_DIR"), "/shared.rs")); }

#[derive(Clone, Debug, PartialEq)]
pub enum Call { EventCreate(u64), Record(u64,u64),
    StreamQuery(u64),
    StreamSync(u64), DeviceSync, Query(u64), EventSync(u64, i32), Elapsed(u64,u64), Capture(u64), Native(&'static str, Vec<u64>,u64) }
pub static CALLS: std::sync::Mutex<Vec<Call>> = std::sync::Mutex::new(Vec::new());
pub fn trace(call: Call) { CALLS.lock().unwrap().push(call); }
pub fn calls() -> Vec<Call> { CALLS.lock().unwrap().clone() }
pub fn clear_calls() { CALLS.lock().unwrap().clear(); }
static DEVICE_ONE: std::sync::OnceLock<worker::SchedulerClient> = std::sync::OnceLock::new();
static NATIVE_MEMORY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static NEXT_MEMORY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(10000);
static CLIENT: std::sync::OnceLock<worker::SchedulerClient> = std::sync::OnceLock::new();
static NATIVE_OVERRIDE: std::sync::OnceLock<fn(&'static str, &[u64]) -> Option<u64>> = std::sync::OnceLock::new();
pub fn npu_limiter() -> &'static worker::SchedulerClient {
    npu_limiter_for_device(externed_api::current_device())
}
pub fn npu_limiter_for_device(logical: i32) -> &'static worker::SchedulerClient {
    client_for_physical(logical as u32)
}
fn client_for_physical(physical: u32) -> &'static worker::SchedulerClient {
    match physical {
        0 => CLIENT.get().expect("test client not installed"),
        1 => DEVICE_ONE.get().expect("target card client not installed"),
        _ => panic!("invalid test physical device"),
    }
}
pub(crate) fn measurement_clients(device: Option<i32>) -> Vec<&'static worker::SchedulerClient> {
    match device {
        Some(0) => CLIENT.get().into_iter().collect(),
        Some(1) => DEVICE_ONE.get().into_iter().collect(),
        Some(_) => Vec::new(),
        None => [CLIENT.get(), DEVICE_ONE.get()].into_iter().flatten().collect(),
    }
}
pub(crate) fn claim_hbm_free(handle: u64, kind: worker::AllocationKind) -> Option<worker::HbmFreeTicket> {
    for client in [CLIENT.get(), DEVICE_ONE.get()].into_iter().flatten() {
        if let Some(ticket) = client.claim_hbm_free(handle, kind) {
            return Some(ticket);
        }
    }
    None
}
pub(crate) fn prepare_hbm_retain() -> worker::HbmRetainTicket {
    worker::prepare_hbm_retain(|| [CLIENT.get(), DEVICE_ONE.get()].into_iter().flatten().cloned().collect())
}
pub(crate) fn retire_context(context: u64) {
    if let Some(client) = CLIENT.get() { client.retire_context(context); }
}
fn native(name: &'static str, args: &[u64]) -> u64 {
    #[cfg(test)] let remaining = worker::audit::remaining(npu_limiter());
    #[cfg(not(test))] let remaining = 0;
    trace(Call::Native(name, args.to_vec(), remaining));
    if let Some(handler) = NATIVE_OVERRIDE.get()
        && let Some(result) = handler(name, args)
    {
        return result;
    }
    if NATIVE_MEMORY.load(std::sync::atomic::Ordering::Acquire) {
        if name == "rtMalloc" || name == "rtMallocPhysical" {
            let handle = NEXT_MEMORY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            unsafe { *(args[0] as *mut u64) = handle; }
        }
        return 0;
    }
    89
}
pub mod externed_api {
    use super::{Call,trace};
    use std::collections::{HashMap, HashSet};
    use std::sync::{LazyLock, Mutex};
    use std::sync::atomic::{AtomicU64,Ordering};
    static OWNERS: LazyLock<Mutex<HashMap<u64, u64>>> = LazyLock::new(Mutex::default);
    static EVENT_STREAMS: LazyLock<Mutex<HashMap<u64, u64>>> = LazyLock::new(Mutex::default);
    static EVENT_TIMESTAMPS: LazyLock<Mutex<HashMap<u64, u64>>> = LazyLock::new(Mutex::default);
    static PENDING_STREAMS: LazyLock<Mutex<HashSet<u64>>> = LazyLock::new(Mutex::default);
    static COMPLETED_EVENTS: LazyLock<Mutex<HashSet<u64>>> = LazyLock::new(Mutex::default);
    static SYNCED_EVENTS: LazyLock<Mutex<HashSet<u64>>> = LazyLock::new(Mutex::default);
    pub static UNSYNCED_ELAPSED_ERROR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    pub static SYNCED_ELAPSED_ERROR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    pub static EVENT_SYNC_ERROR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    static UPDATING_STREAMS: LazyLock<Mutex<HashSet<u64>>> = LazyLock::new(Mutex::default);
    fn track_resource(handle: u64) { OWNERS.lock().unwrap().insert(handle, CONTEXT.get()); }
    fn check_resource(handle: u64) {
        if let Some(owner) = OWNERS.lock().unwrap().get(&handle) {
            assert_eq!(*owner, CONTEXT.get(), "timing resource reused in another context");
        }
    }
    static NEXT: AtomicU64 = AtomicU64::new(100);
    pub static CAPTURE_STATUS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    pub static FAIL_NEXT_EVENT_CREATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    pub static FAIL_QUERY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    pub static QUERY_UNAVAILABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    pub static ELAPSED_BITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(2.5f32.to_bits());
    pub const RT_ERROR_NONE: u64 = 0;
    pub const RT_ERROR_MEMORY_ALLOCATION: u64 = 207001;
    pub const DEFAULT_CONTEXT: u64 = 901;
    pub fn default_stream_handle(context: u64) -> u64 { 10_000 + context }
    pub unsafe fn current_default_stream() -> Option<u64> {
        let stream = default_stream_handle(CONTEXT.get());
        track_resource(stream);
        Some(stream)
    }
    pub unsafe fn rtEventCreate(out: *mut u64) -> usize { unsafe { *out = NEXT.fetch_add(1,Ordering::Relaxed); } track_resource(unsafe { *out }); trace(Call::EventCreate(CONTEXT.get())); 0 }
    pub unsafe fn create_measurement_event(out: *mut u64) -> i32 {
        if FAIL_NEXT_EVENT_CREATE.swap(false, Ordering::Relaxed) {
            return 17;
        }
        unsafe { rtEventCreate(out) as i32 }
    }
    pub unsafe fn rtEventRecord(event: u64, stream: u64) -> usize {
        check_resource(event);
        check_resource(stream);
        assert!(!UPDATING_STREAMS.lock().unwrap().contains(&stream), "recorded an event during a graph task update");
        trace(Call::Record(event, stream));
        let mut events = EVENT_STREAMS.lock().unwrap();
        if let Some(previous) = events.get(&event) {
            assert!(!event_pending(event, *previous), "re-recorded an unfinished event");
        }
        COMPLETED_EVENTS.lock().unwrap().remove(&event);
        SYNCED_EVENTS.lock().unwrap().remove(&event);
        events.insert(event, stream);
        0
    }
    pub fn hold_stream(stream: u64) {
        PENDING_STREAMS.lock().unwrap().insert(stream);
    }
    pub fn complete_stream(stream: u64) {
        PENDING_STREAMS.lock().unwrap().remove(&stream);
    }
    pub fn complete_event(event: u64) {
        COMPLETED_EVENTS.lock().unwrap().insert(event);
    }
    fn event_pending(event: u64, stream: u64) -> bool {
        PENDING_STREAMS.lock().unwrap().contains(&stream)
            && !COMPLETED_EVENTS.lock().unwrap().contains(&event)
    }
    pub fn begin_task_update(stream: u64) {
        assert!(UPDATING_STREAMS.lock().unwrap().insert(stream));
    }
    pub fn end_task_update(stream: u64) {
        assert!(UPDATING_STREAMS.lock().unwrap().remove(&stream));
    }
    pub unsafe fn query_event_status(event: u64) -> Result<bool, i32> {
        check_resource(event);
        trace(Call::Query(event));
        if QUERY_UNAVAILABLE.load(Ordering::Relaxed) {
            return Err(libc::ENOSYS);
        }
        if FAIL_QUERY.load(Ordering::Relaxed) {
            return Err(17);
        }
        let stream = EVENT_STREAMS.lock().unwrap().get(&event).copied().expect("query before event record");
        Ok(!event_pending(event, stream))
    }
    pub static FAIL_STREAM_QUERY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    pub unsafe fn query_stream_status(stream: u64) -> Result<bool, i32> {
        check_resource(stream);
        assert!(!UPDATING_STREAMS.lock().unwrap().contains(&stream));
        trace(Call::StreamQuery(stream));
        if FAIL_STREAM_QUERY.load(Ordering::Relaxed) { return Err(17); }
        Ok(!PENDING_STREAMS.lock().unwrap().contains(&stream))
    }
    pub unsafe fn rtStreamSynchronize(stream: u64) -> i32 { check_resource(stream); trace(Call::StreamSync(stream)); 0 }
    pub unsafe fn rtDeviceSynchronize() -> i32 { trace(Call::DeviceSync); 0 }
    pub fn set_event_timestamp(event: u64, timestamp: u64) {
        EVENT_TIMESTAMPS.lock().unwrap().insert(event, timestamp);
    }
    pub unsafe fn event_timestamp(event: u64) -> Option<u64> {
        check_resource(event);
        EVENT_TIMESTAMPS.lock().unwrap().get(&event).copied()
    }
    pub unsafe fn sync_timing_event(event: u64, timeout_ms: i32) -> i32 {
        check_resource(event);
        trace(Call::EventSync(event, timeout_ms));
        let stream = EVENT_STREAMS.lock().unwrap()[&event];
        assert!(!event_pending(event, stream), "synchronized an unfinished event");
        let rc = EVENT_SYNC_ERROR.load(Ordering::Acquire);
        if rc == 0 {
            SYNCED_EVENTS.lock().unwrap().insert(event);
        }
        rc
    }
    pub unsafe fn rtEventElapsedTime(out: *mut f32, first: u64, last: u64) -> usize {
        check_resource(first);
        check_resource(last);
        trace(Call::Elapsed(first, last));
        let rc = if SYNCED_EVENTS.lock().unwrap().contains(&last) {
            SYNCED_ELAPSED_ERROR.load(Ordering::Acquire)
        } else {
            UNSYNCED_ELAPSED_ERROR.load(Ordering::Acquire)
        };
        if rc != 0 { return rc as usize; }
        let ms = f32::from_bits(ELAPSED_BITS.load(Ordering::Relaxed));
        let mut timestamps = EVENT_TIMESTAMPS.lock().unwrap();
        let start = *timestamps.entry(first).or_insert(4_000);
        timestamps.entry(last).or_insert(start.saturating_add((ms * 1000.0) as u64));
        unsafe { *out = ms; }
        0
    }
    std::thread_local! { static CONTEXT: std::cell::Cell<u64> = const { std::cell::Cell::new(DEFAULT_CONTEXT) }; }
    pub fn set_context(context: u64) { CONTEXT.set(context); }
    pub unsafe fn rtCtxSetCurrent(context: u64) -> i32 { set_context(context); 0 }
    pub unsafe fn rtCtxGetCurrent(out: *mut u64) -> i32 { unsafe { *out = CONTEXT.get() }; 0 }
    pub unsafe fn rtGetDevicePhyIdByIndex(logical: u32, out: *mut u32) -> i32 {
        if logical > 1 { return 107001; }
        unsafe { *out = logical }; 0
    }
    std::thread_local! { static DEVICE: std::cell::Cell<i32> = const { std::cell::Cell::new(0) }; }
    pub fn current_device() -> i32 { DEVICE.get() }
    pub unsafe fn rtSetDevice(device: i32) -> i32 { DEVICE.set(device); 0 }
    pub unsafe fn rtGetDevice(out: *mut i32) -> i32 { unsafe { *out=DEVICE.get(); } 0 }
    pub unsafe fn rtStreamGetCaptureInfo(stream: u64, status: *mut u32,_: *mut u64) -> i32 { trace(Call::Capture(stream)); unsafe { *status=CAPTURE_STATUS.load(Ordering::Relaxed); } 0 }
}
