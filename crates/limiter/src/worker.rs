use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::sync::{MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use log::{info, warn};

use crate::check_rts;
use crate::config::{
    MANAGER_HEARTBEAT_TIMEOUT_US, ManagerConfig, SchedPolicy, VIRTUAL_OVERHEAD_MB,
};
use crate::externed_api::*;
use crate::shmem::{
    self, LocalContainerShmem, MAX_WORKERS, ProcessOwner, STATE_IDLE, STATE_MEASURING,
    STATE_RUNNING, futex, heartbeat_is_fresh, monotonic_time_us,
};

/// Max time a worker waits for the manager to create + initialize shmem before
/// giving up. Requested limits fail closed rather than accepting stale shared
/// state or falling back to an unregulated stub.
const SHMEM_WAIT_TIMEOUT_SECS: u64 = 10;
const LEASE_POLL_US: u64 = 200_000;
const LEASE_RECOVERY_GRACE: Duration = Duration::from_secs(5);
const ACTIVE_PHASE_POLL_US: u64 = 200;
const MAX_MEASURED_STREAMS: usize = 16;
const MEASUREMENT_POLL_INTERVAL: Duration = Duration::from_micros(200);
const EVENT_QUERY_RETRY_INTERVAL: Duration = Duration::from_millis(100);
// A Graph update wakes waiters without changing the manager's state word.
const GRAPH_UPDATE_RECHECK_US: u64 = 5_000;

/// Atomically subtract `v` from `a`, saturating at 0 (never wraps to ~2^64 on an
/// accounting slip). Returns true if it hit the floor, so the caller can heal.
fn atomic_saturating_sub(a: &std::sync::atomic::AtomicU64, v: u64) -> bool {
    a.fetch_update(Ordering::SeqCst, Ordering::Acquire, |cur| {
        Some(cur.saturating_sub(v))
    })
    .map(|prev| prev < v)
    .unwrap_or(false)
}

/// Authoritative per-card ledger: counter zero in each process slot includes
/// pending reservations and allocations. Other entries remain for ABI compatibility.
/// SeqCst publication before admission ensures the last concurrent reservation
/// observes all still-live earlier reservations. Contention may reject both
/// callers conservatively, but cannot admit more than the limit.
fn ledger_total(shmem: &LocalContainerShmem) -> Option<u64> {
    shmem
        .procs
        .iter()
        .map(|slot| &slot.hbm_used[0])
        .try_fold(0u64, |sum, used| {
            sum.checked_add(used.load(Ordering::SeqCst))
        })
}

/// Publish a sampled compatibility metric; admission uses the per-slot ledger.
fn publish_usage(shmem: &LocalContainerShmem) {
    // Compatibility telemetry only. Never use this sampled aggregate for admission.
    shmem
        .memory_used
        .store(ledger_total(shmem).unwrap_or(u64::MAX), Ordering::Release);
}

/// Negative PID holds a slot while it is being retired or initialized. If the
/// owner dies mid-cleanup, a subsequent reaper can claim and finish the cleanup.
fn retire_slot(slot: &shmem::ProcessSlot, previous: u64, cleaner: u64) -> bool {
    let claim = ProcessOwner::encode(
        -ProcessOwner::pid(cleaner),
        ProcessOwner::start_ticks(cleaner),
    );
    if !slot.pid.replace(previous, claim) {
        return false;
    }
    for used in &slot.hbm_used {
        used.store(0, Ordering::SeqCst);
    }
    slot.pending_launches.store(0, Ordering::Release);
    slot.is_active.store(0, Ordering::Release);
    slot.pid.publish(0);
    true
}

/// Retire exited owners, including abandoned negative-PID cleanup claims.
/// The sampled aggregate is telemetry; admission reads the owned reservations.
pub(crate) fn reclaim_dead_process_slots(shmem: &LocalContainerShmem) {
    let cleaner = current_process_owner();
    reclaim_dead_process_slots_as(shmem, cleaner);
}

fn reclaim_dead_process_slots_as(shmem: &LocalContainerShmem, cleaner: u64) {
    for slot in &shmem.procs {
        let owner = slot.pid.snapshot();
        let pid = ProcessOwner::pid(owner).saturating_abs();
        let birth = ProcessOwner::start_ticks(owner);
        let exited = if owner == 0 {
            false
        } else if pid == ProcessOwner::pid(cleaner) {
            let current_birth = ProcessOwner::start_ticks(cleaner);
            birth != 0 && current_birth != 0 && birth != current_birth
        } else {
            !process_matches(pid, birth)
        };
        if exited {
            retire_slot(slot, owner, cleaner);
        }
    }
    publish_usage(shmem);
}

#[derive(Debug, Default)]
struct InnerLock {
    batch_active: bool,
    current_batch_id: u64,
    generation: u32,
    admitted_tokens: AtomicU64,
    in_flight: AtomicU64,
    // Keep unresolved submissions until they return, even after batch rollover.
    outstanding_by_stream: HashMap<StreamIdentity, Arc<AtomicU64>>,
    streams: Vec<DispatchStream>,
    uncertain: AtomicBool,
    measurement_attempted: bool,
    measurement: Measurement,
}

impl InnerLock {
    fn can_track_stream(&self, stream: StreamIdentity) -> bool {
        let asynchronous = self
            .streams
            .iter()
            .filter(|s| s.stream != StreamIdentity::SYNCHRONOUS);
        self.streams.len() < MAX_MEASURED_STREAMS
            || stream == StreamIdentity::SYNCHRONOUS
            || asynchronous.count() < MAX_MEASURED_STREAMS
    }
}

#[derive(Debug)]
struct DispatchStream {
    stream: StreamIdentity,
    submitted: AtomicBool,
    replay: AtomicBool,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct StreamIdentity {
    handle: u64,
    generation: u64,
}

impl StreamIdentity {
    /// Reserve an invalid context for synchronous calls with no caller stream.
    pub const SYNCHRONOUS: Self = Self::new(0, u64::MAX);

    pub const fn new(handle: u64, generation: u64) -> Self {
        Self { handle, generation }
    }
}

impl From<u64> for StreamIdentity {
    fn from(handle: u64) -> Self {
        Self::new(handle, 0)
    }
}

#[derive(Debug)]
struct GraphUpdate {
    context: u64,
    active: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct BatchId {
    generation: u32,
    number: u64,
}

#[derive(Debug, Default)]
enum Measurement {
    #[default]
    Available,
    Started(BatchId, StreamIdentity),
    Pending(PendingMeasurement),
    Inspecting,
    Unavailable,
}

/// An event set stays reserved until every successful record can be retired.
#[derive(Debug)]
struct PendingMeasurement {
    batch: BatchId,
    events: Vec<u64>,
    replay_streams: Vec<StreamIdentity>,
    timed_tail: Option<u64>,
    can_report: bool,
    retry_query_at: Option<Instant>,
}

#[derive(Clone, Copy)]
pub enum LaunchKind {
    Kernel,
    Replay,
}

enum LaunchOutcome {
    Submitted(LaunchKind),
    Failed,
    Canceled,
}

#[derive(Default)]
#[must_use = "complete the ticket after the native launch returns"]
pub struct LaunchTicket {
    submission: Option<(Arc<ContextTiming>, Arc<AtomicU64>)>,
    dispatch: Option<(BatchId, Option<usize>)>,
    pending: Option<(&'static shmem::ProcessSlot, u32)>,
}

impl LaunchTicket {
    fn track(
        mut self,
        timing: &Arc<ContextTiming>,
        lock: &InnerLock,
        identity: StreamIdentity,
        dispatch: Option<(BatchId, Option<usize>)>,
    ) -> Self {
        if dispatch.is_some() {
            lock.admitted_tokens.fetch_add(1, Ordering::Relaxed);
            lock.in_flight.fetch_add(1, Ordering::Relaxed);
        }
        let outstanding = lock.outstanding_by_stream[&identity].clone();
        outstanding.fetch_add(1, Ordering::Relaxed);
        self.submission = Some((timing.clone(), outstanding));
        self.dispatch = dispatch;
        self
    }

    pub fn complete(self, success: bool) {
        self.complete_as(success, LaunchKind::Kernel);
    }

    pub fn complete_as(mut self, success: bool, kind: LaunchKind) {
        self.finish(if success {
            LaunchOutcome::Submitted(kind)
        } else {
            LaunchOutcome::Failed
        });
    }

    /// Cancel only when no native launch was attempted.
    pub fn cancel(mut self) {
        self.finish(LaunchOutcome::Canceled);
    }

    fn finish(&mut self, outcome: LaunchOutcome) {
        if let Some((slot, pid)) = self.pending.take() {
            if pid != std::process::id() {
                self.submission = None;
                return;
            }
            slot.pending_launches.fetch_sub(1, Ordering::Release);
        }
        let Some((timing, outstanding)) = self.submission.take() else {
            return;
        };
        let lock = timing.lock.read().unwrap();
        if let Some((batch, stream)) = self.dispatch.take()
            && lock.batch_active
            && lock.current_batch_id == batch.number
            && lock.generation == batch.generation
        {
            match (outcome, stream) {
                (LaunchOutcome::Canceled, _) => {
                    lock.admitted_tokens.fetch_sub(1, Ordering::Relaxed);
                    let shared = timing.shmem;
                    if shared.manager_generation.load(Ordering::Acquire) == batch.generation
                        && shared.state.load(Ordering::Acquire) == STATE_RUNNING
                    {
                        shared.tokens_remaining.cancel(batch.number);
                    }
                }
                (LaunchOutcome::Submitted(kind), Some(stream)) => {
                    let target = &lock.streams[stream];
                    target.submitted.store(true, Ordering::Relaxed);
                    if matches!(kind, LaunchKind::Replay) {
                        target.replay.store(true, Ordering::Relaxed);
                    }
                }
                _ => lock.uncertain.store(true, Ordering::Relaxed),
            }
            lock.in_flight.fetch_sub(1, Ordering::AcqRel);
        }
        outstanding.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Drop for LaunchTicket {
    fn drop(&mut self) {
        self.finish(LaunchOutcome::Failed);
    }
}

/// Runtime virtual addresses and opaque physical-memory handles are separate namespaces.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum AllocationKind {
    Virtual,
    Physical,
}

/// CANN exposes 4 KiB device chunks within shared 2 MiB driver mappings.
const DEVICE_MAP_SIZE: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AclCharge {
    Bytes(u64),
    DeviceChunks(u64),
}

enum Reservation {
    Pending(u64),
    Published {
        handle: u64,
        record: Arc<HbmAllocationRecord>,
    },
    RolledBack,
    Settled,
}

/// The caller may lend a pending reservation to one matching virtual allocation.
/// After publication the live record owns the charge even if the caller fails.
#[must_use]
pub struct HbmTransaction<'a> {
    client: &'a SchedulerClient,
    requested: u64,
    kind: AllocationKind,
    reservation: Reservation,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AllocationOrigin {
    Direct,
    Delegate,
}

pub enum SettlementError {
    Native(u64),
    OverQuota,
    ReleaseFailed,
}

impl HbmTransaction<'_> {
    pub fn can_lend(&self, client: &SchedulerClient, size: u64, kind: AllocationKind) -> bool {
        kind == AllocationKind::Virtual
            && self.kind == kind
            && std::ptr::eq(self.client, client)
            && self.requested == size
            && matches!(
                self.reservation,
                Reservation::Pending(_) | Reservation::RolledBack
            )
    }

    pub fn reserve_for_retry(&mut self) -> bool {
        if matches!(self.reservation, Reservation::RolledBack) {
            // The compensating free refunded the previous attempt's charge.
            let Some(retry) = self.client.begin_hbm(self.requested, self.kind) else {
                return false;
            };
            self.reservation = retry.reservation;
        }
        true
    }

    pub fn partially_reserved(&self) -> bool {
        matches!(self.reservation, Reservation::Pending(bytes) if bytes < self.requested)
    }

    /// A failed delegate leaves the reservation available for retry. Successful
    /// publication transfers it to a particular allocation, even across address reuse.
    pub fn finish<F: FnOnce() -> u64>(
        &mut self,
        origin: AllocationOrigin,
        native: Result<u64, u64>,
        prepare: impl FnOnce(u64) -> (AclCharge, F),
    ) -> Result<(), SettlementError> {
        let handle = match native {
            Ok(handle) => handle,
            Err(rc) => {
                match self.reservation {
                    Reservation::Pending(bytes) if origin == AllocationOrigin::Direct => {
                        self.client.refund_hbm(bytes);
                        self.reservation = Reservation::Settled;
                    }
                    Reservation::RolledBack if rc == RT_ERROR_MEMORY_ALLOCATION => {
                        return Err(SettlementError::OverQuota);
                    }
                    _ => {}
                }
                return Err(SettlementError::Native(rc));
            }
        };

        if matches!(self.reservation, Reservation::Settled) {
            return Err(SettlementError::OverQuota);
        }
        let Some((record, booked)) = self.resolve_record(handle) else {
            return Ok(());
        };
        self.reservation = match origin {
            AllocationOrigin::Delegate => Reservation::Published {
                handle,
                record: record.clone(),
            },
            AllocationOrigin::Direct => Reservation::Settled,
        };
        if self.kind == AllocationKind::Physical {
            return Ok(());
        }
        let (charge, release) = prepare(handle);
        if matches!(charge, AclCharge::Bytes(n) if Some(n) == booked)
            || self.client.adjust_record(handle, charge, Some(&record))
        {
            return Ok(());
        }
        self.rollback(handle, &record, release)
    }

    fn resolve_record(&self, handle: u64) -> Option<(Arc<HbmAllocationRecord>, Option<u64>)> {
        match &self.reservation {
            Reservation::Pending(bytes) => Some((
                self.client.publish_hbm(handle, *bytes, self.kind),
                Some(*bytes),
            )),
            Reservation::Published { .. } | Reservation::RolledBack
                if !self.client.owns_hbm_handle(handle) =>
            {
                Some((self.client.publish_hbm(handle, 0, self.kind), Some(0)))
            }
            Reservation::Published {
                handle: previous,
                record,
            } if *previous == handle => Some((record.clone(), None)),
            // An independent sibling already settled this result.
            Reservation::Published { .. } | Reservation::RolledBack | Reservation::Settled => None,
        }
    }

    fn rollback(
        &mut self,
        handle: u64,
        record: &Arc<HbmAllocationRecord>,
        release: impl FnOnce() -> u64,
    ) -> Result<(), SettlementError> {
        let Some(ticket) = self
            .client
            .claim_free_record(handle, self.kind, Some(record))
        else {
            return Err(SettlementError::ReleaseFailed);
        };
        let result = release();
        ticket.finish(result);
        if result != RT_ERROR_NONE {
            return Err(SettlementError::ReleaseFailed);
        }
        self.reservation = Reservation::RolledBack;
        Err(SettlementError::OverQuota)
    }
}

#[derive(Default)]
struct DeviceMappings {
    refs: HashMap<u64, u32>,
    live_bytes: u64,
}

impl DeviceMappings {
    /// Only the two ends of a contiguous allocation can share mappings with live chunks.
    fn reusable_bytes(&self) -> u64 {
        let capacity = self.refs.len() as u64 * DEVICE_MAP_SIZE;
        capacity
            .saturating_sub(self.live_bytes)
            .min(2 * (DEVICE_MAP_SIZE - 4096))
    }

    fn pages(ptr: u64, size: u64) -> std::ops::RangeInclusive<u64> {
        ptr / DEVICE_MAP_SIZE..=(ptr + (size - 1)) / DEVICE_MAP_SIZE
    }

    fn release(&mut self, ptr: u64, size: u64) -> u64 {
        let mut refund = 0;
        for page in Self::pages(ptr, size) {
            let count = self.refs.get_mut(&page).unwrap();
            *count -= 1;
            if *count == 0 {
                self.refs.remove(&page);
                refund += DEVICE_MAP_SIZE;
            }
        }
        self.live_bytes -= size;
        refund
    }
}

/// Private backing identity. Retained physical handles share one byte charge.
type HbmAllocationRecord = Mutex<HbmAllocationState>;

#[derive(Debug)]
struct HbmAllocationState {
    charge: AclCharge,
    live_refs: u64,
    pending_free: u64,
    pending_retain: u64,
    refunded: bool,
}

/// A claim on one native release, tied to the pre-call backing identity.
#[derive(Debug)]
#[must_use = "complete the ticket after the native free returns"]
pub struct HbmFreeTicket {
    client: SchedulerClient,
    handle: u64,
    kind: AllocationKind,
    record: Arc<HbmAllocationRecord>,
}

impl HbmFreeTicket {
    pub fn finish(self, result: u64) {
        // A fork from a native callback may return through the parent's hook
        // stack. Only the originating process may complete this ticket.
        if self.client.inner.owner_pid != std::process::id() {
            return;
        }
        let mut map = self.client.inner.hbm_handle_map.lock().unwrap();
        let mut state = self.record.lock().unwrap();
        state.pending_free -= 1;
        if result == RT_ERROR_NONE {
            state.live_refs -= 1;
        } else {
            match map.entry((self.kind, self.handle)) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(self.record.clone());
                }
                std::collections::hash_map::Entry::Occupied(entry)
                    if !Arc::ptr_eq(entry.get(), &self.record) =>
                {
                    // A valid native failure cannot have freed this backing
                    // for reuse. Never overwrite a newer allocation's record.
                    warn!(
                        "[Limiter] failed free of {:?} handle 0x{:x} conflicts with a newer allocation; original charge {:?} retained",
                        self.kind, self.handle, state.charge
                    );
                }
                _ => {}
            }
            warn!(
                "[Limiter] native free FAILED (code: {}), handle: 0x{:x}. Quota not released.",
                result, self.handle
            );
        }
        let refund =
            retire_hbm_record(&mut map, (self.kind, self.handle), &self.record, &mut state);
        let charge = state.charge;
        drop(state);
        drop(map);
        if refund {
            let size = match charge {
                AclCharge::DeviceChunks(size) => self
                    .client
                    .inner
                    .device_mappings
                    .lock()
                    .unwrap()
                    .release(self.handle, size),
                AclCharge::Bytes(size) => size,
            };
            self.client.refund_hbm(size);
        }
    }
}

/// A retain returns its backing handle only after native code completes. A
/// process-private scope pins both existing and newly published physical
/// records until the returned handle can be matched to its current identity.
#[derive(Debug)]
#[must_use = "complete the ticket after the native retain returns"]
pub struct HbmRetainTicket {
    pid: u32,
    id: u64,
}

#[derive(Debug)]
struct ScopedHbmRecord {
    client: SchedulerClient,
    handle: u64,
    record: Arc<HbmAllocationRecord>,
}

struct HbmRetainScopes {
    pid: u32,
    next_id: u64,
    active: HashMap<u64, Vec<ScopedHbmRecord>>,
}

impl HbmRetainScopes {
    fn new(pid: u32) -> Self {
        Self {
            pid,
            next_id: 0,
            active: HashMap::new(),
        }
    }
}

// Check PID before touching a mutex inherited across fork. Published states
// are retained: dropping inherited clients could clear the parent's SHM slot.
struct ProcessRetainScopes {
    pid: u32,
    scopes: Mutex<HbmRetainScopes>,
}

static HBM_RETAIN_SCOPES: std::sync::atomic::AtomicPtr<ProcessRetainScopes> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

fn retain_scopes() -> std::sync::MutexGuard<'static, HbmRetainScopes> {
    let pid = std::process::id();
    loop {
        let old = HBM_RETAIN_SCOPES.load(Ordering::Acquire);
        if !old.is_null() && unsafe { (*old).pid } == pid {
            return unsafe { &*old }.scopes.lock().unwrap();
        }
        let fresh = Box::into_raw(Box::new(ProcessRetainScopes {
            pid,
            scopes: Mutex::new(HbmRetainScopes::new(pid)),
        }));
        if HBM_RETAIN_SCOPES
            .compare_exchange(old, fresh, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return unsafe { &*fresh }.scopes.lock().unwrap();
        }
        // A losing state was never published and contains no client records.
        unsafe {
            drop(Box::from_raw(fresh));
        }
    }
}

/// Do not create clients here. Allocations published by any client while this
/// scope is live also join it in post_alloc_hbm_kind below.
pub fn prepare_hbm_retain(clients: impl FnOnce() -> Vec<SchedulerClient>) -> HbmRetainTicket {
    let mut scopes = retain_scopes();
    let mut records = Vec::new();
    // Collect registered clients only after acquiring the scope lock. A new
    // client's allocation either appears here or joins the published scope.
    for client in clients() {
        let map = client.inner.hbm_handle_map.lock().unwrap();
        for (&(kind, handle), record) in map.iter() {
            if kind != AllocationKind::Physical {
                continue;
            }
            let mut state = record.lock().unwrap();
            if !state.refunded {
                state.pending_retain += 1;
                records.push(ScopedHbmRecord {
                    client: client.clone(),
                    handle,
                    record: record.clone(),
                });
            }
        }
    }
    let id = scopes.next_id;
    scopes.next_id = id.checked_add(1).expect("retain scope overflow");
    scopes.active.insert(id, records);
    HbmRetainTicket {
        pid: scopes.pid,
        id,
    }
}

impl HbmRetainTicket {
    pub fn finish(self, retained_handle: Option<u64>) {
        if self.pid != std::process::id() {
            return;
        }
        let mut scopes = retain_scopes();
        let Some(records) = scopes.active.remove(&self.id) else {
            return;
        };
        let mut refunds = Vec::new();
        for ScopedHbmRecord {
            client,
            handle,
            record,
        } in records
        {
            let mut map = client.inner.hbm_handle_map.lock().unwrap();
            let mut state = record.lock().unwrap();
            if retained_handle == Some(handle)
                && map
                    .get(&(AllocationKind::Physical, handle))
                    .is_some_and(|current| Arc::ptr_eq(current, &record))
            {
                // Only this process's charged current generation is eligible.
                state.live_refs = state
                    .live_refs
                    .checked_add(1)
                    .expect("physical reference overflow");
            }
            state.pending_retain -= 1;
            if retire_hbm_record(
                &mut map,
                (AllocationKind::Physical, handle),
                &record,
                &mut state,
            ) {
                let AclCharge::Bytes(size) = state.charge else {
                    unreachable!("physical handles are charged in bytes");
                };
                refunds.push((client.clone(), size));
            }
        }
        drop(scopes);
        for (client, size) in refunds {
            client.refund_hbm(size);
        }
    }
}

fn retire_hbm_record(
    map: &mut HashMap<(AllocationKind, u64), Arc<HbmAllocationRecord>>,
    key: (AllocationKind, u64),
    record: &Arc<HbmAllocationRecord>,
    state: &mut HbmAllocationState,
) -> bool {
    if state.live_refs != 0
        || state.pending_free != 0
        || state.pending_retain != 0
        || state.refunded
    {
        return false;
    }
    state.refunded = true;
    if map
        .get(&key)
        .is_some_and(|current| Arc::ptr_eq(current, record))
    {
        map.remove(&key);
    }
    true
}

#[derive(Clone, Debug)]
pub struct SchedulerClient {
    inner: Arc<SchedulerClientInner>,
}

#[derive(Debug)]
struct ContextTiming {
    shmem: &'static LocalContainerShmem,
    my_slot_idx: usize,
    lock: RwLock<InnerLock>,
    retired: AtomicBool,
    start_event: AtomicU64,
    tail_events: Mutex<Vec<u64>>,
}

struct SchedulerClientInner {
    shmem: &'static LocalContainerShmem,
    owner_pid: u32,
    my_proc_idx: usize,
    physical_id: u32,
    contexts: Mutex<HashMap<u64, Arc<ContextTiming>>>,
    collector: OnceLock<thread::Thread>,
    measurement_lifecycle: Mutex<()>,
    graph_updates: std::sync::RwLock<HashMap<StreamIdentity, GraphUpdate>>,
    hbm_handle_map: Mutex<HashMap<(AllocationKind, u64), Arc<HbmAllocationRecord>>>,
    device_mappings: Mutex<DeviceMappings>,
    /// True for the no-op stub (no shmem / no manager). All limit checks are
    /// short-circuited so the worker never blocks on the state futex.
    is_stub: bool,
    sched_policy: SchedPolicy,
}

impl fmt::Debug for SchedulerClientInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SchedulerClientInner")
            .field("physical_id", &self.physical_id)
            .field("my_proc_idx", &self.my_proc_idx)
            .field("shmem", &self.shmem)
            .finish()
    }
}

impl Default for SchedulerClient {
    fn default() -> Self {
        Self::new()
    }
}

impl SchedulerClient {
    /// Resolve the current logical device without treating its index as a physical ID.
    pub fn new() -> Self {
        let mut logical = -1;
        assert_eq!(
            unsafe { rtGetDevice(&mut logical) },
            0,
            "rtGetDevice failed"
        );
        assert!(logical >= 0, "negative current device ID");
        let mut physical = 0;
        assert_eq!(
            unsafe { rtGetDevicePhyIdByIndex(logical as u32, &mut physical) },
            0,
            "rtGetDevicePhyIdByIndex failed"
        );
        Self::for_device(physical)
    }

    /// One client owns the memory and scheduling domain for one physical card.
    pub fn for_device(physical_id: u32) -> Self {
        let my_pid = std::process::id() as i32;
        let config = ManagerConfig::from_env()
            .unwrap_or_else(|error| panic!("{error}"))
            .for_device(physical_id);
        crate::config::require_distinct_shmem_paths(
            &config.global_shm_path,
            &config.local_shm_path,
        );
        let sched_policy = config.sched_policy;
        let shmem_path = &config.local_shm_path;
        info!("[Worker PID:{my_pid}] initialize physical device {physical_id}");
        let deadline = Instant::now() + Duration::from_secs(SHMEM_WAIT_TIMEOUT_SECS);
        let mut mapped = None;
        let shmem = loop {
            // Retain a single mapping while waiting for publication. Reopening
            // an existing, not-ready file leaks a mapping on every retry.
            if mapped.is_none() {
                match shmem::setup::open_local(shmem_path) {
                    Ok(local) => mapped = Some(local),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        panic!("[Worker PID:{my_pid}] cannot open local shared memory: {error}")
                    }
                }
            }
            if let Some(s) = mapped
                && Self::shared_manager_ready(s, &config, monotonic_time_us)
            {
                break s;
            }
            if Instant::now() >= deadline {
                panic!(
                    "[Worker PID:{my_pid}] timed out after {SHMEM_WAIT_TIMEOUT_SECS}s waiting for a live device {physical_id} manager with matching limits"
                );
            }
            thread::sleep(Duration::from_millis(200));
        };
        let my_proc_idx = Self::register_proc_slot(shmem, my_pid);
        Self {
            inner: Arc::new(SchedulerClientInner {
                owner_pid: std::process::id(),
                shmem,
                my_proc_idx,
                physical_id,
                contexts: Mutex::new(HashMap::new()),
                collector: OnceLock::new(),
                measurement_lifecycle: Mutex::new(()),
                graph_updates: std::sync::RwLock::new(HashMap::new()),
                hbm_handle_map: Mutex::new(HashMap::new()),
                device_mappings: Mutex::default(),
                is_stub: false,
                sched_policy,
            }),
        }
    }

    fn shared_manager_ready(
        shared: &LocalContainerShmem,
        config: &ManagerConfig,
        now_us: impl FnOnce() -> u64,
    ) -> bool {
        if shared.initialized.load(Ordering::Acquire) != 1 {
            return false;
        }
        let generation = shared.manager_generation.load(Ordering::Acquire);
        let pid = shared.manager_pid.load(Ordering::Acquire);
        let heartbeat = shared.manager_heartbeat.load(Ordering::Acquire);
        let index = shared.manager_global_idx.load(Ordering::Acquire);
        let valid_index = if config.sched_policy.is_time_sliced() {
            (0..shmem::MAX_MANAGERS as i32).contains(&index)
        } else {
            index == -1
        };
        let expected_overdraft = if config.sched_policy == SchedPolicy::Overdraft {
            config.overdraft.limit
        } else {
            0
        };
        generation != 0
            && pid > 0
            && heartbeat_is_fresh(now_us(), heartbeat, MANAGER_HEARTBEAT_TIMEOUT_US)
            && valid_index
            && shared.policy_id.load(Ordering::Acquire) == config.sched_policy.shared_id()
            && shared.memory_limit.load(Ordering::Acquire)
                == config.memory_limit_mb * 1024 * 1024
            && shared.compute_limit.load(Ordering::Acquire) == config.shared_compute_limit()
            && shared.overdraft_limit.load(Ordering::Acquire) == expected_overdraft
            && proc_alive(pid)
            // Election invalidates initialized before replacing the lease;
            // generation and PID rechecks reject a takeover during this read.
            && shared.initialized.load(Ordering::Acquire) == 1
            && shared.manager_generation.load(Ordering::Acquire) == generation
            && shared.manager_pid.load(Ordering::Acquire) == pid
    }

    fn current_context() -> u64 {
        let mut context = 0;
        assert_eq!(
            unsafe { rtCtxGetCurrent(&mut context) },
            0,
            "rtCtxGetCurrent failed"
        );
        context
    }

    fn context_timing(&self, context: u64) -> Arc<ContextTiming> {
        let mut contexts = self.inner.contexts.lock().unwrap();
        contexts
            .entry(context)
            .or_insert_with(|| {
                let my_slot_idx =
                    Self::register_worker_slot(self.inner.shmem, std::process::id() as i32);
                Arc::new(ContextTiming {
                    shmem: self.inner.shmem,
                    my_slot_idx,
                    lock: RwLock::new(InnerLock::default()),
                    retired: AtomicBool::new(false),
                    start_event: AtomicU64::new(0),
                    tail_events: Mutex::new(Vec::new()),
                })
            })
            .clone()
    }

    /// Forget timing resources after CANN has successfully destroyed their context.
    /// Allocations belong to this card's client and survive context retirement.
    pub fn retire_context(&self, context: u64) {
        self.inner
            .graph_updates
            .write()
            .unwrap()
            .retain(|_, update| update.context != context);
        let timing = self.inner.contexts.lock().unwrap().remove(&context);
        if let Some(timing) = timing {
            let mut lock = timing.lock.write().unwrap();
            timing.retired.store(true, Ordering::Release);
            let shmem = self.inner.shmem;
            if lock.batch_active
                && lock.current_batch_id == shmem.batch_id.load(Ordering::Acquire)
                && lock.generation == shmem.manager_generation.load(Ordering::Acquire)
            {
                // The destroyed context can no longer emit its pending GPU timing report.
                let _ = shmem.active_workers.fetch_update(
                    Ordering::AcqRel,
                    Ordering::Acquire,
                    |active| Some(active.saturating_sub(1)),
                );
            }
            lock.batch_active = false;
            let report = &shmem.reports[timing.my_slot_idx];
            let preserve_report = report.batch_id.load(Ordering::Acquire) != 0
                && report.batch_id.load(Ordering::Relaxed)
                    == shmem.batch_id.load(Ordering::Acquire)
                && shmem.state.load(Ordering::Acquire) != STATE_IDLE;
            if !preserve_report {
                report.batch_id.store(0, Ordering::Relaxed);
                report.cpu_start_us.store(0, Ordering::Relaxed);
                report.duration_us.store(0, Ordering::Relaxed);
                shmem.measurement_started_us[timing.my_slot_idx].store(0, Ordering::Relaxed);
            }
            // Publish retirement before releasing the PID ownership claim.
            report
                .occupied
                .store(if preserve_report { 2 } else { 0 }, Ordering::Release);
            report.pid.store(0, Ordering::Release);
        }
    }

    pub fn pause_measurement(&self) -> MutexGuard<'_, ()> {
        self.inner.measurement_lifecycle.lock().unwrap()
    }

    pub fn retire_stream(&self, stream: StreamIdentity) {
        if !self.inner.sched_policy.is_time_sliced() {
            return;
        }
        self.inner.graph_updates.write().unwrap().remove(&stream);
        for timing in self.inner.contexts.lock().unwrap().values() {
            let lock = timing.lock.read().unwrap();
            if lock.batch_active && lock.streams.iter().any(|entry| entry.stream == stream) {
                lock.uncertain.store(true, Ordering::Release);
            }
        }
    }

    /// Graph updates replace recorded tasks and use the normal admission path only on replay.
    pub fn graph_task_update(
        &self,
        stream: impl FnOnce() -> StreamIdentity,
        start: bool,
        operation: impl FnOnce() -> i32,
    ) -> i32 {
        if !self.is_time_sliced() {
            return operation();
        }
        let stream = stream();
        let mut updates = self.inner.graph_updates.write().unwrap();
        let result = operation();
        if start && result == 0 {
            let mut context = 0;
            unsafe { rtCtxGetCurrent(&mut context) };
            updates.insert(
                stream,
                GraphUpdate {
                    context,
                    active: true,
                },
            );
            drop(updates);
            futex::wake_all(&self.inner.shmem.state);
        } else if !start && result == 0 {
            updates.remove(&stream);
        } else if !start && let Some(update) = updates.get_mut(&stream) {
            update.active = false;
        }
        result
    }

    /// Used to return a successful cross-card free to the allocation's owning domain.
    pub fn owns_hbm_handle(&self, handle: u64) -> bool {
        self.owns_hbm_handle_kind(handle, AllocationKind::Virtual)
    }

    pub fn owns_hbm_handle_kind(&self, handle: u64, kind: AllocationKind) -> bool {
        self.inner
            .hbm_handle_map
            .lock()
            .unwrap()
            .get(&(kind, handle))
            .is_some_and(|record| {
                let state = record.lock().unwrap();
                state.live_refs > state.pending_free
            })
    }

    fn register_worker_slot(shmem: &'static LocalContainerShmem, pid: i32) -> usize {
        // Claim the PID first. If this process dies before it publishes
        // occupied, a successor can still identify and reclaim the claim.
        for (i, slot) in shmem.reports.iter().enumerate() {
            let owner = slot.pid.load(Ordering::Acquire);
            if owner != 0 && proc_alive(owner) {
                continue;
            }
            let pending_report = || {
                let batch = slot.batch_id.load(Ordering::Acquire);
                batch != 0
                    && batch == shmem.batch_id.load(Ordering::Acquire)
                    && shmem.state.load(Ordering::Acquire) != STATE_IDLE
            };
            if pending_report() {
                continue;
            }
            let claimed = slot
                .pid
                .compare_exchange(owner, pid, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok();
            if !claimed {
                continue;
            }
            // A context could have claimed, reported and retired while our
            // observed PID was free. Recheck with exclusive slot ownership.
            if pending_report() {
                slot.pid.store(owner, Ordering::Release);
                continue;
            }
            slot.occupied.store(0, Ordering::Release);
            slot.batch_id.store(0, Ordering::Relaxed);
            slot.duration_us.store(0, Ordering::Relaxed);
            slot.cpu_start_us.store(0, Ordering::Relaxed);
            shmem.measurement_started_us[i].store(0, Ordering::Relaxed);
            shmem.admitted_tokens[i].store(0, Ordering::Relaxed);
            slot.occupied.store(1, Ordering::Release);
            return i;
        }

        panic!(
            "[Scheduler] Registry full ({} workers). Increase MAX_WORKERS.",
            MAX_WORKERS
        );
    }

    /// Claim a process slot without clearing an existing same-process ledger.
    fn register_proc_slot(shmem: &'static LocalContainerShmem, pid: i32) -> usize {
        let owner = current_process_owner();
        reclaim_dead_process_slots_as(shmem, owner);
        for (i, slot) in shmem.procs.iter().enumerate() {
            if slot.pid.load(Ordering::SeqCst) == pid {
                return i;
            }
        }
        for (i, slot) in shmem.procs.iter().enumerate() {
            if slot.pid.replace(
                0,
                ProcessOwner::encode(-pid, ProcessOwner::start_ticks(owner)),
            ) {
                for used in &slot.hbm_used {
                    used.store(0, Ordering::SeqCst);
                }
                slot.pending_launches.store(0, Ordering::Relaxed);
                slot.is_active.store(1, Ordering::Release);
                slot.pid.publish(owner);
                publish_usage(shmem);
                return i;
            }
        }
        panic!("[Scheduler] Process registry full. Increase MAX_PROCESSES.");
    }
}

// Limit computing power
impl SchedulerClient {
    /// Publish before the token CAS so closing a grant observes even a paused admission.
    #[inline]
    fn try_consume_one_token(&self, batch: u64) -> Option<LaunchTicket> {
        let remaining = &self.inner.shmem.tokens_remaining;
        let snapshot = remaining.snapshot();
        let current_batch = || {
            self.inner.shmem.state.load(Ordering::Acquire) == STATE_RUNNING
                && self.inner.shmem.batch_id.load(Ordering::Acquire) == batch
        };
        if snapshot & shmem::NormalTokens::MAX_TOKENS == 0
            || !current_batch()
            || !self.admission_manager_is_live()
        {
            return None;
        }
        let mut ticket = LaunchTicket::default();
        if self.inner.sched_policy == SchedPolicy::Dynamic {
            let slot = &self.inner.shmem.procs[self.inner.my_proc_idx];
            slot.pending_launches.fetch_add(1, Ordering::Relaxed);
            ticket.pending = Some((slot, self.inner.owner_pid));
        }
        (remaining.try_acquire(snapshot, batch)
            && self.admission_manager_is_live()
            && current_batch())
        .then_some(ticket)
    }

    #[cfg(test)]
    #[allow(dead_code)]
    fn try_same_stream_token(&self, user_stream: u64) -> bool {
        let timing = self.context_timing(Self::current_context());
        let ticket = self.try_context_stream_token(&timing, user_stream.into());
        let admitted = ticket.is_some();
        if let Some(ticket) = ticket {
            ticket.complete(true);
        }
        admitted
    }

    fn try_context_stream_token(
        &self,
        timing: &Arc<ContextTiming>,
        user_stream: StreamIdentity,
    ) -> Option<LaunchTicket> {
        let lock = timing.lock.try_read().ok()?;
        let batch = self.batch_id();
        let stream = lock
            .streams
            .iter()
            .position(|known| known.stream == user_stream)?;
        if !timing.retired.load(Ordering::Acquire)
            && lock.batch_active
            && lock.current_batch_id == batch.number
            && lock.generation == batch.generation
            && let Some(ticket) = self.try_consume_one_token(batch.number)
        {
            return Some(ticket.track(timing, &lock, user_stream, Some((batch, Some(stream)))));
        }
        None
    }

    fn batch_id(&self) -> BatchId {
        BatchId {
            generation: self.inner.shmem.manager_generation.load(Ordering::Acquire),
            number: self.inner.shmem.batch_id.load(Ordering::Acquire),
        }
    }

    pub fn wait_for_token(&self, user_stream: u64) -> LaunchTicket {
        self.wait_for_stream_token(|| user_stream.into())
    }

    pub fn is_time_sliced(&self) -> bool {
        !self.inner.is_stub && self.inner.sched_policy.is_time_sliced()
    }

    pub fn wait_for_stream_token(&self, stream: impl FnOnce() -> StreamIdentity) -> LaunchTicket {
        self.wait_for_admission(stream, None)
            .expect("unbounded admission cannot time out")
    }

    pub fn wait_for_sync_token(&self, deadline: Option<Instant>) -> Option<LaunchTicket> {
        self.wait_for_admission(|| StreamIdentity::SYNCHRONOUS, deadline)
    }

    fn wait_for_admission(
        &self,
        stream: impl FnOnce() -> StreamIdentity,
        deadline: Option<Instant>,
    ) -> Option<LaunchTicket> {
        if !self.is_time_sliced() {
            return Some(LaunchTicket::default());
        }
        let user_stream = stream();
        let read_updates = || {
            (user_stream != StreamIdentity::SYNCHRONOUS)
                .then(|| self.inner.graph_updates.read().unwrap())
        };
        let update_active = |updates: &HashMap<StreamIdentity, GraphUpdate>| {
            updates
                .get(&user_stream)
                .is_some_and(|update| update.active)
        };
        if read_updates().as_deref().is_some_and(update_active) {
            return Some(LaunchTicket::default());
        }

        let timing = self.context_timing(Self::current_context());
        let wait_start = {
            let updates = read_updates();
            if updates.as_deref().is_some_and(update_active) {
                return Some(LaunchTicket::default());
            }
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return None;
            }
            if let Some(ticket) = self.try_context_stream_token(&timing, user_stream) {
                return Some(ticket);
            }
            Instant::now()
        };

        let shared = self.inner.shmem;
        let wait = |state, interval_us: u64| {
            let us = deadline.map_or(interval_us, |end| {
                interval_us.min(end.saturating_duration_since(Instant::now()).as_micros() as u64)
            });
            if us > 0 {
                futex::wait_timeout(&shared.state, state, us);
            }
        };
        let mut next_lease_check = wait_start + Duration::from_micros(LEASE_POLL_US);
        let mut lease_lost_at = None;
        loop {
            let now = Instant::now();
            if deadline.is_some_and(|end| now >= end) {
                return None;
            }
            if now >= next_lease_check {
                next_lease_check = now + Duration::from_micros(LEASE_POLL_US);
                if self.admission_manager_is_live() {
                    lease_lost_at = None;
                } else if now.duration_since(*lease_lost_at.get_or_insert(now))
                    >= LEASE_RECOVERY_GRACE
                {
                    eprintln!(
                        "[hami-vnpu-core] device {} manager did not recover during compute admission",
                        self.inner.physical_id
                    );
                    unsafe { libc::_exit(78) }
                }
            }
            let mut lock = if let Some(end) = deadline {
                let Ok(guard) = timing.lock.try_write() else {
                    wait(shared.state.load(Ordering::Acquire), ACTIVE_PHASE_POLL_US);
                    continue;
                };
                if Instant::now() >= end {
                    return None;
                }
                guard
            } else {
                timing.lock.write().unwrap()
            };
            assert!(
                !timing.retired.load(Ordering::Acquire),
                "submission uses a destroyed context"
            );
            let updates = read_updates();
            if updates.as_deref().is_some_and(update_active) {
                return Some(LaunchTicket::default());
            }
            let state = shared.state.load(Ordering::Acquire);
            let batch = self.batch_id();

            match state {
                STATE_RUNNING => {
                    let Some(ticket) = self.try_consume_one_token(batch.number) else {
                        drop(updates);
                        drop(lock);
                        wait(STATE_RUNNING, ACTIVE_PHASE_POLL_US);
                        continue;
                    };
                    drop(updates);
                    if !lock.batch_active
                        || lock.current_batch_id != batch.number
                        || lock.generation != batch.generation
                    {
                        self.begin_batch(&timing, &mut lock, batch, user_stream);
                    }

                    let mut stream = lock
                        .streams
                        .iter()
                        .position(|known| known.stream == user_stream);
                    if stream.is_none() && lock.can_track_stream(user_stream) {
                        stream = Some(lock.streams.len());
                        lock.streams.push(DispatchStream {
                            stream: user_stream,
                            submitted: AtomicBool::new(false),
                            replay: AtomicBool::new(false),
                        });
                    }
                    lock.outstanding_by_stream.entry(user_stream).or_default();
                    return Some(ticket.track(&timing, &lock, user_stream, Some((batch, stream))));
                }
                STATE_MEASURING => {
                    drop(updates);
                    drop(lock);
                    if shared.state.load(Ordering::Acquire) == STATE_MEASURING {
                        wait(STATE_MEASURING, GRAPH_UPDATE_RECHECK_US);
                    }
                }
                _ => {
                    let limit = shared.overdraft_limit.load(Ordering::Acquire);
                    let timed_out = wait_start.elapsed().as_micros()
                        >= shared.overdraft_timeout_us.load(Ordering::Relaxed) as u128;
                    if limit > 0 && self.try_idle_overdraft(timed_out) {
                        lock.outstanding_by_stream.entry(user_stream).or_default();
                        return Some(LaunchTicket::default().track(
                            &timing,
                            &lock,
                            user_stream,
                            None,
                        ));
                    }
                    drop(updates);
                    drop(lock);
                    if shared.state.load(Ordering::Acquire) == STATE_IDLE {
                        let interval_us = if limit > 0 {
                            shared
                                .overdraft_poll_interval_us
                                .load(Ordering::Relaxed)
                                .clamp(1, GRAPH_UPDATE_RECHECK_US)
                        } else {
                            GRAPH_UPDATE_RECHECK_US
                        };
                        wait(STATE_IDLE, interval_us);
                    }
                }
            }
        }
    }

    fn begin_batch(
        &self,
        timing: &ContextTiming,
        lock: &mut InnerLock,
        batch: BatchId,
        stream: StreamIdentity,
    ) {
        let shared = self.inner.shmem;
        lock.current_batch_id = batch.number;
        lock.generation = batch.generation;
        lock.batch_active = true;
        lock.admitted_tokens.store(0, Ordering::Relaxed);
        lock.in_flight.store(0, Ordering::Relaxed);
        lock.outstanding_by_stream
            .retain(|_, count| count.load(Ordering::Relaxed) != 0);
        lock.streams.clear();
        lock.uncertain.store(false, Ordering::Relaxed);
        lock.measurement_attempted = false;
        shared.measurement_started_us[timing.my_slot_idx].store(0, Ordering::Relaxed);
        shared.active_workers.fetch_add(1, Ordering::Release);

        if stream != StreamIdentity::SYNCHRONOUS
            && !lock.outstanding_by_stream.contains_key(&stream)
            && matches!(lock.measurement, Measurement::Available)
        {
            let mut event = timing.start_event.load(Ordering::Relaxed);
            if event == 0 {
                let mut new_event = 0;
                if check_rts!(unsafe { create_measurement_event(&mut new_event) }) == 0 {
                    event = new_event;
                    timing.start_event.store(event, Ordering::Relaxed);
                }
            }
            if event != 0 && self.record_measurement_event(event, stream) {
                lock.measurement = Measurement::Started(batch, stream);
            }
        }
        self.start_collector().unpark();
    }

    fn admission_manager_is_live(&self) -> bool {
        let local = self.inner.shmem;
        let heartbeat = local.manager_heartbeat.load(Ordering::Acquire);
        local.initialized.load(Ordering::Acquire) == 1
            && heartbeat_is_fresh(monotonic_time_us(), heartbeat, MANAGER_HEARTBEAT_TIMEOUT_US)
    }

    fn try_idle_overdraft(&self, timed_out: bool) -> bool {
        let shared = self.inner.shmem;
        if shared.overdraft_limit.load(Ordering::Relaxed) == 0 || !self.admission_manager_is_live()
        {
            return false;
        }
        let acquired = shared.overdraft_pool.try_acquire_idle(
            &shared.state,
            &shared.batch_id,
            STATE_IDLE,
            &shared.overdraft_limit,
            timed_out,
        );
        // If the lease expired during acquisition, retire the old ticket.
        // Refunding it could reopen an allowance that a new manager closed.
        acquired && self.admission_manager_is_live()
    }

    /// One collector handles all timing contexts for this device in the process.
    fn start_collector(&self) -> &thread::Thread {
        self.inner.collector.get_or_init(|| {
            let weak = Arc::downgrade(&self.inner);
            thread::Builder::new()
                .name("hami-npu-timing".into())
                .spawn(move || {
                    while let Some(inner) = weak.upgrade() {
                        let client = Self { inner };
                        let active = client.poll_measurements();
                        drop(client);
                        thread::park_timeout(if active {
                            MEASUREMENT_POLL_INTERVAL
                        } else {
                            Duration::from_millis(100)
                        });
                    }
                })
                .expect("cannot start NPU timing collector")
                .thread()
                .clone()
        })
    }

    /// Serialize SDK inspection with CANN handle destruction, independently of admission.
    fn poll_measurements(&self) -> bool {
        let Ok(_guard) = self.inner.measurement_lifecycle.try_lock() else {
            return true;
        };
        let contexts: Vec<_> = self
            .inner
            .contexts
            .lock()
            .unwrap()
            .iter()
            .map(|(&context, timing)| (context, timing.clone()))
            .collect();
        let mut active = false;
        for (context, timing) in contexts {
            active |= self.poll_context(context, &timing);
        }
        active
    }

    fn poll_context(&self, context: u64, timing: &ContextTiming) -> bool {
        let pending = {
            let Ok(mut lock) = timing.lock.try_write() else {
                return true;
            };
            if timing.retired.load(Ordering::Acquire)
                || matches!(lock.measurement, Measurement::Unavailable)
            {
                return false;
            }
            let state = self.inner.shmem.state.load(Ordering::Acquire);
            let batch = self.batch_id();
            let current = lock.batch_active
                && lock.current_batch_id == batch.number
                && lock.generation == batch.generation;
            let can_close = current
                && state == STATE_MEASURING
                && !lock.measurement_attempted
                && lock.in_flight.load(Ordering::Acquire) == 0;
            match std::mem::replace(&mut lock.measurement, Measurement::Inspecting) {
                Measurement::Pending(pending)
                    if pending.retry_query_at.is_some_and(|at| Instant::now() < at) =>
                {
                    lock.measurement = Measurement::Pending(pending);
                    return false;
                }
                Measurement::Pending(mut pending) => {
                    pending.can_report &= current && !lock.uncertain.load(Ordering::Acquire);
                    pending
                }
                Measurement::Started(started, _) if started != batch || state == STATE_IDLE => {
                    PendingMeasurement {
                        batch: started,
                        events: vec![timing.start_event.load(Ordering::Relaxed)],
                        replay_streams: Vec::new(),
                        timed_tail: None,
                        can_report: false,
                        retry_query_at: None,
                    }
                }
                measurement if can_close => {
                    lock.measurement_attempted = true;
                    let start = match measurement {
                        Measurement::Started(_, stream) => Some(stream),
                        _ => None,
                    };
                    let streams = if lock.uncertain.load(Ordering::Acquire) {
                        Vec::new()
                    } else {
                        lock.streams
                            .iter()
                            .filter(|stream| stream.submitted.load(Ordering::Relaxed))
                            .map(|s| (s.stream, s.replay.load(Ordering::Relaxed)))
                            .collect()
                    };
                    self.inner.shmem.measurement_started_us[timing.my_slot_idx]
                        .store(shmem::monotonic_time_us(), Ordering::Release);
                    drop(lock);
                    return self.close_measurement(context, timing, batch, start, streams);
                }
                measurement => {
                    lock.measurement = measurement;
                    return current && state != STATE_IDLE && !lock.measurement_attempted;
                }
            }
        };
        if context != 0 && check_rts!(unsafe { rtCtxSetCurrent(context) }) == 0 {
            self.finish_measurement(timing, pending)
        } else {
            timing.lock.write().unwrap().measurement = Measurement::Unavailable;
            false
        }
    }

    /// Poll mixed-batch replay streams without injecting collector events into the graph.
    fn close_measurement(
        &self,
        context: u64,
        timing: &ContextTiming,
        batch: BatchId,
        start: Option<StreamIdentity>,
        streams: Vec<(StreamIdentity, bool)>,
    ) -> bool {
        if context == 0 || check_rts!(unsafe { rtCtxSetCurrent(context) }) != 0 {
            timing.lock.write().unwrap().measurement = Measurement::Unavailable;
            return false;
        }
        let mut pending = PendingMeasurement {
            batch,
            replay_streams: Vec::new(),
            events: start
                .map(|_| timing.start_event.load(Ordering::Relaxed))
                .into_iter()
                .collect(),
            timed_tail: None,
            can_report: streams.is_empty(),
            retry_query_at: None,
        };
        if !streams.is_empty() && self.is_measuring(batch) {
            let mut tails = timing.tail_events.lock().unwrap();
            let mut asynchronous = streams
                .iter()
                .filter(|(s, _)| *s != StreamIdentity::SYNCHRONOUS);
            let multiple = asynchronous.clone().nth(1).is_some();
            let mut index = 0;
            let recorded = asynchronous.all(|&(stream, replay)| {
                if multiple && replay {
                    pending.replay_streams.push(stream);
                    return true;
                }
                if index == tails.len() {
                    let mut event = 0;
                    if check_rts!(unsafe { create_measurement_event(&mut event) }) != 0
                        || event == 0
                    {
                        return false;
                    }
                    tails.push(event);
                }
                let tail = tails[index];
                index += 1;
                if !self.record_measurement_event(tail, stream) {
                    return false;
                }
                pending.events.push(tail);
                if streams.len() == 1 && start == Some(stream) {
                    pending.timed_tail = Some(tail);
                }
                true
            });
            pending.can_report = recorded;
        }
        self.finish_measurement(timing, pending)
    }

    fn record_measurement_event(&self, event: u64, requested: StreamIdentity) -> bool {
        self.inspect_measurement_stream(requested, |stream| {
            check_rts!(unsafe { rtEventRecord(event, stream) }) == 0
        }) == Some(true)
    }

    fn inspect_measurement_stream<T>(
        &self,
        requested: StreamIdentity,
        inspect: impl FnOnce(u64) -> T,
    ) -> Option<T> {
        let stream = if requested.handle == 0 {
            unsafe { current_default_stream() }?
        } else {
            requested.handle
        };
        let updates = self.inner.graph_updates.read().unwrap();
        let mut status = 0;
        let mut model = 0;
        (!updates.contains_key(&requested)
            && (stream == requested.handle
                || !updates.keys().any(|update| update.handle == stream))
            && check_rts!(unsafe { rtStreamGetCaptureInfo(stream, &mut status, &mut model) }) == 0
            && status == 0)
            .then(|| inspect(stream))
    }

    fn is_measuring(&self, batch: BatchId) -> bool {
        self.inner.shmem.state.load(Ordering::Acquire) == STATE_MEASURING
            && self.batch_id() == batch
    }

    fn finish_measurement(&self, timing: &ContextTiming, mut pending: PendingMeasurement) -> bool {
        for &event in &pending.events {
            match unsafe { query_event_status(event) } {
                Ok(true) => continue,
                Ok(false) => {
                    timing.lock.write().unwrap().measurement = Measurement::Pending(pending);
                    return true;
                }
                Err(libc::ENOSYS) => {
                    pending.retry_query_at = Some(Instant::now() + EVENT_QUERY_RETRY_INTERVAL);
                    timing.lock.write().unwrap().measurement = Measurement::Pending(pending);
                    return false;
                }
                Err(code) => {
                    warn!("[Limiter] cannot query NPU timing event: {code}");
                    timing.lock.write().unwrap().measurement = Measurement::Unavailable;
                    return false;
                }
            }
        }

        pending.events.clear();
        while let Some(&stream) = pending.replay_streams.last() {
            if !pending.can_report || !self.is_measuring(pending.batch) {
                break;
            }
            match self.inspect_measurement_stream(stream, |s| unsafe { query_stream_status(s) }) {
                Some(Ok(true)) => {
                    pending.replay_streams.pop();
                }
                Some(Ok(false)) => {
                    timing.lock.write().unwrap().measurement = Measurement::Pending(pending);
                    return true;
                }
                _ => {
                    pending.can_report = false;
                    break;
                }
            }
        }
        let interval = if pending.can_report && self.is_measuring(pending.batch) {
            let measured = pending
                .timed_tail
                .and_then(|tail| {
                    Self::measured_interval(timing.start_event.load(Ordering::Relaxed), tail)
                })
                .filter(|(start, _)| {
                    *start != shmem::REPORT_ELAPSED_ONLY
                        || self.inner.shmem.active_workers.load(Ordering::Acquire) == 1
                })
                .unwrap_or((0, 0));
            Some(measured)
        } else {
            None
        };
        let mut lock = timing.lock.write().unwrap();
        lock.measurement = Measurement::Available;
        if let Some((start_us, duration_us)) = interval
            && self.is_measuring(pending.batch)
            && lock.batch_active
            && lock.generation == pending.batch.generation
            && lock.current_batch_id == pending.batch.number
            && !lock.uncertain.load(Ordering::Acquire)
        {
            let shared = self.inner.shmem;
            let slot = &shared.reports[timing.my_slot_idx];
            slot.cpu_start_us.store(start_us, Ordering::Relaxed);
            slot.duration_us.store(duration_us, Ordering::Relaxed);
            shared.admitted_tokens[timing.my_slot_idx].store(
                lock.admitted_tokens.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
            slot.batch_id.store(pending.batch.number, Ordering::Release);
            shared.reported_count.fetch_add(1, Ordering::Release);
            lock.batch_active = false;
        }
        true
    }

    fn measured_interval(start: u64, tail: u64) -> Option<(u64, u64)> {
        let elapsed_us = Self::elapsed_time(start, tail)?;
        if let Some(start_us) = unsafe { event_timestamp(start) }
            && let Some(end_us) = unsafe { event_timestamp(tail) }
            && end_us & shmem::REPORT_CLOCK_MASK == 0
            && let Some(duration_us) = end_us.checked_sub(start_us)
            && duration_us > 0
            && duration_us.abs_diff(elapsed_us) <= 2
        {
            return Some((shmem::REPORT_DEVICE_CLOCK | start_us, duration_us));
        }
        Some((shmem::REPORT_ELAPSED_ONLY, elapsed_us))
    }

    fn elapsed_time(start: u64, tail: u64) -> Option<u64> {
        let mut ms = 0.0;
        if check_rts!(unsafe { rtEventElapsedTime(&mut ms, start, tail) }) != 0 {
            return None;
        }
        let us = f64::from(ms) * 1000.0;
        (us.is_finite() && us > 0.0 && us < u64::MAX as f64).then_some(us as u64)
    }
}

// Limit HBM
impl SchedulerClient {
    pub fn begin_hbm(&self, size: u64, kind: AllocationKind) -> Option<HbmTransaction<'_>> {
        let bytes = if self.check_memory_quota(size) == RT_ERROR_NONE {
            size
        } else if kind == AllocationKind::Virtual {
            self.reserve_shared_hbm(size)?
        } else {
            return None;
        };
        Some(HbmTransaction {
            client: self,
            requested: size,
            kind,
            reservation: Reservation::Pending(bytes),
        })
    }

    /// Publish an owned reservation, then conservatively check all process slots.
    pub fn check_memory_quota(&self, size: u64) -> u64 {
        if self.inner.is_stub {
            return RT_ERROR_NONE;
        }
        let shmem = self.inner.shmem;
        let limit = shmem.memory_limit.load(Ordering::Acquire);
        if limit == 0 {
            return RT_ERROR_NONE;
        }
        let used = &shmem.procs[self.inner.my_proc_idx].hbm_used[0];
        // Publish ownership BEFORE admission and BEFORE the native allocator.
        // An exited process's pending allocation is now reclaimable too.
        if used
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                current.checked_add(size)
            })
            .is_err()
        {
            return RT_ERROR_MEMORY_ALLOCATION;
        }
        let fits = |total: Option<u64>| total.is_some_and(|total| total <= limit);
        if !fits(ledger_total(shmem)) {
            reclaim_dead_process_slots(shmem);
            if !fits(ledger_total(shmem)) {
                atomic_saturating_sub(used, size);
                publish_usage(shmem);
                return RT_ERROR_MEMORY_ALLOCATION;
            }
        }
        publish_usage(shmem);
        RT_ERROR_NONE
    }

    /// Reserve the minimum new mappings after a full ACL reservation failed.
    pub fn reserve_shared_hbm(&self, size: u64) -> Option<u64> {
        let reusable = self.inner.device_mappings.lock().unwrap().reusable_bytes();
        let needed = size
            .saturating_sub(reusable)
            .checked_next_multiple_of(DEVICE_MAP_SIZE)?;
        if needed == 0 {
            return Some(0);
        }
        (needed < size && self.check_memory_quota(needed) == RT_ERROR_NONE).then_some(needed)
    }

    pub fn adjust_acl_hbm(&self, ptr: u64, charge: AclCharge) -> bool {
        self.adjust_record(ptr, charge, None)
    }

    fn adjust_record(
        &self,
        ptr: u64,
        charge: AclCharge,
        expected: Option<&Arc<HbmAllocationRecord>>,
    ) -> bool {
        if self.inner.owner_pid != std::process::id() {
            return true;
        }
        let map = self.inner.hbm_handle_map.lock().unwrap();
        let Some(record) = map.get(&(AllocationKind::Virtual, ptr)) else {
            return expected.is_some();
        };
        if expected.is_some_and(|old| !Arc::ptr_eq(record, old)) {
            return true;
        }
        let mut state = record.lock().unwrap();
        let (reserved, previous, size) = match (state.charge, charge) {
            (AclCharge::Bytes(reserved), AclCharge::Bytes(size)) => {
                if size <= reserved {
                    return true;
                }
                if self.check_memory_quota(size - reserved) != RT_ERROR_NONE {
                    return false;
                }
                state.charge = charge;
                return true;
            }
            (AclCharge::Bytes(reserved), AclCharge::DeviceChunks(size)) => (reserved, 0, size),
            (
                AclCharge::DeviceChunks(previous),
                AclCharge::DeviceChunks(size) | AclCharge::Bytes(size),
            ) => {
                if size <= previous {
                    return true;
                }
                (0, previous, size)
            }
        };
        if size == 0 || ptr.checked_add(size - 1).is_none() {
            return false;
        }
        // ACL padding can extend a Runtime chunk into additional mappings.
        // Only the newly covered suffix gains references.
        let first = if previous == 0 {
            ptr / DEVICE_MAP_SIZE
        } else {
            (ptr + (previous - 1)) / DEVICE_MAP_SIZE + 1
        };
        let range = first..=(ptr + (size - 1)) / DEVICE_MAP_SIZE;
        let mut pages = self.inner.device_mappings.lock().unwrap();
        let cost = range
            .clone()
            .filter(|p| !pages.refs.contains_key(p))
            .count() as u64
            * DEVICE_MAP_SIZE;
        if cost > reserved && self.check_memory_quota(cost - reserved) != RT_ERROR_NONE {
            return false;
        }
        for page in range {
            *pages.refs.entry(page).or_default() += 1;
        }
        pages.live_bytes += size - previous;
        state.charge = AclCharge::DeviceChunks(size);
        if cost < reserved {
            self.refund_hbm(reserved - cost);
        }
        true
    }

    pub fn post_alloc_hbm(&self, p: u64, size: u64, rts_return: u64) {
        self.post_alloc_hbm_kind(p, size, rts_return, AllocationKind::Virtual);
    }

    pub fn post_alloc_hbm_kind(&self, p: u64, size: u64, rts_return: u64, kind: AllocationKind) {
        if self.inner.is_stub || self.inner.owner_pid != std::process::id() {
            return;
        }
        if rts_return == RT_ERROR_NONE {
            self.publish_hbm(p, size, kind);
        } else {
            self.refund_hbm(size);
        }
    }

    fn publish_hbm(&self, p: u64, size: u64, kind: AllocationKind) -> Arc<HbmAllocationRecord> {
        // Global scope -> card map -> record is the only retain lock order.
        // No one holds any of these guards while executing native code.
        let mut scopes = (kind == AllocationKind::Physical).then(retain_scopes);
        let mut map = self.inner.hbm_handle_map.lock().unwrap();
        let pending_retain = scopes
            .as_ref()
            .map_or(0, |scopes| scopes.active.len() as u64);
        let record = Arc::new(Mutex::new(HbmAllocationState {
            charge: AclCharge::Bytes(size),
            live_refs: 1,
            pending_free: 0,
            pending_retain,
            refunded: false,
        }));
        if let Some(scopes) = scopes.as_mut() {
            for records in scopes.active.values_mut() {
                records.push(ScopedHbmRecord {
                    client: self.clone(),
                    handle: p,
                    record: record.clone(),
                });
            }
        }
        map.insert((kind, p), record.clone());
        record
    }

    pub fn post_free_hbm(&self, handle: u64, ret: u64) {
        self.post_free_hbm_kind(handle, ret, AllocationKind::Virtual);
    }

    /// Claim the old record before calling native code. A concurrent allocation
    /// may reuse its numeric handle after the native free but before its caller
    /// returns; completing this ticket must not remove that newer record.
    pub fn claim_hbm_free(&self, handle: u64, kind: AllocationKind) -> Option<HbmFreeTicket> {
        self.claim_free_record(handle, kind, None)
    }

    fn claim_free_record(
        &self,
        handle: u64,
        kind: AllocationKind,
        expected: Option<&Arc<HbmAllocationRecord>>,
    ) -> Option<HbmFreeTicket> {
        let mut map = self.inner.hbm_handle_map.lock().unwrap();
        let record = map.get(&(kind, handle))?.clone();
        if expected.is_some_and(|old| !Arc::ptr_eq(old, &record)) {
            return None;
        }
        let mut state = record.lock().unwrap();
        if state.refunded || state.live_refs <= state.pending_free {
            return None;
        }
        state.pending_free += 1;
        if kind == AllocationKind::Virtual {
            // Ordinary addresses have a single reference. Detach now so an
            // alias cannot claim it and a reused address gets a new identity.
            map.remove(&(kind, handle));
        }
        drop(state);
        Some(HbmFreeTicket {
            client: self.clone(),
            handle,
            kind,
            record,
        })
    }

    fn refund_hbm(&self, size: u64) {
        debug_assert_eq!(self.inner.owner_pid, std::process::id());
        let slot = &self.inner.shmem.procs[self.inner.my_proc_idx];
        atomic_saturating_sub(&slot.hbm_used[0], size);
        publish_usage(self.inner.shmem);
    }

    // Compatibility for callers that already completed a synchronous operation.
    // Native interceptors claim a ticket BEFORE entering CANN instead.
    pub fn post_free_hbm_kind(&self, handle: u64, ret: u64, kind: AllocationKind) {
        if ret == RT_ERROR_NONE {
            if let Some(ticket) = self.claim_hbm_free(handle, kind) {
                ticket.finish(ret);
            } else {
                warn!(
                    "[Limiter] Free Success but Handle 0x{:x} was untracked!",
                    handle
                );
            }
        } else {
            warn!(
                "[Limiter] native free FAILED (code: {}), handle: 0x{:x}. Quota not released.",
                ret, handle
            );
        }
    }

    /// Reap dead process reservations without overwriting live or pending allocations.
    pub fn recalculate_usage(&self) -> u64 {
        self.recalculate_usage_for_device(0)
    }

    pub fn recalculate_usage_for_device(&self, device: usize) -> u64 {
        // Each physical card owns a separate domain whose counter is index zero.
        if device != 0 {
            return 0;
        }
        reclaim_dead_process_slots(self.inner.shmem);
        ledger_total(self.inner.shmem).unwrap_or(u64::MAX)
    }

    /// Return (free, total) quota bounds in bytes for a limited card.
    pub fn hbm_quota_info(&self) -> Option<(usize, usize)> {
        let shmem = self.inner.shmem;
        let quota = shmem.memory_limit.load(Ordering::Relaxed) as usize;
        if quota == 0 {
            return None;
        }
        let used = ledger_total(shmem).unwrap_or(u64::MAX) as usize;
        let overhead_bytes = VIRTUAL_OVERHEAD_MB * 1024 * 1024;
        let free = quota.saturating_sub(used).saturating_sub(overhead_bytes);
        Some((free, quota))
    }

    pub fn is_hbm_limited(&self) -> bool {
        self.inner.shmem.memory_limit.load(Ordering::Relaxed) > 0
    }

    pub fn get_hbm_quota(&self) -> u64 {
        self.inner.shmem.memory_limit.load(Ordering::Relaxed)
    }

    /// Create a no-op stub for environments without shared memory (e.g. TBE subprocesses).
    /// All HBM limit checks and compute tracking will be disabled.
    pub fn stub() -> Self {
        // Leak a zeroed shmem on the heap so we have a static reference.
        let shmem: &'static LocalContainerShmem =
            Box::leak(Box::new(unsafe { std::mem::zeroed() }));
        Self {
            inner: Arc::new(SchedulerClientInner {
                owner_pid: std::process::id(),
                shmem,
                physical_id: 0,
                my_proc_idx: 0,
                contexts: Mutex::new(HashMap::new()),
                collector: OnceLock::new(),
                measurement_lifecycle: Mutex::new(()),
                graph_updates: std::sync::RwLock::new(HashMap::new()),
                hbm_handle_map: Mutex::new(HashMap::new()),
                device_mappings: Mutex::default(),
                is_stub: true,
                sched_policy: SchedPolicy::Dynamic,
            }),
        }
    }

    /// Returns the raw device utilization (no per-pod split).
    pub fn get_compute_share(&self, device_util: u32) -> u32 {
        device_util
    }
}

fn process_fields(stat: &str) -> Option<(&str, Option<u32>)> {
    // comm can contain spaces and right parentheses. Everything after its
    // closing delimiter is numeric except the first field (state).
    let (_, fields) = stat.rsplit_once(") ")?;
    let mut fields = fields.split_whitespace();
    let state = fields.next()?;
    let birth = fields.nth(18).and_then(|ticks| ticks.parse::<u64>().ok());
    Some((state, birth.map(|ticks| (ticks as u32).max(1))))
}

fn current_process_owner() -> u64 {
    let pid = std::process::id() as i32;
    let stat = std::fs::read_to_string("/proc/self/stat").ok();
    let birth = stat
        .as_deref()
        .and_then(process_fields)
        .and_then(|(_, birth)| birth);
    ProcessOwner::encode(pid, birth.unwrap_or(0))
}

fn process_matches(pid: i32, birth: u32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => match process_fields(&stat) {
            Some(("Z" | "X" | "x", _)) => false,
            Some((_, Some(actual))) if birth != 0 => birth == actual,
            _ => true, // Keep the charge when process identity is unavailable.
        },
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

pub(crate) fn proc_alive(pid: i32) -> bool {
    pid == std::process::id() as i32 || process_matches(pid, 0)
}

#[cfg(test)]
mod tests {
    use super::{
        SchedulerClient, SchedulerClientInner, current_process_owner, ledger_total, retire_slot,
    };
    use crate::externed_api::{RT_ERROR_MEMORY_ALLOCATION, RT_ERROR_NONE};
    use crate::{config::SchedPolicy, shmem::LocalContainerShmem};
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Barrier, Mutex, OnceLock};
    use std::thread;

    fn test_client(shmem: &'static LocalContainerShmem) -> SchedulerClient {
        test_client_on_device(shmem, 0)
    }

    fn test_client_on_device(
        shmem: &'static LocalContainerShmem,
        physical_id: u32,
    ) -> SchedulerClient {
        SchedulerClient {
            inner: Arc::new(SchedulerClientInner {
                owner_pid: std::process::id(),
                shmem,
                my_proc_idx: 0,
                physical_id,
                contexts: Mutex::new(HashMap::new()),
                collector: OnceLock::new(),
                measurement_lifecycle: Mutex::new(()),
                graph_updates: std::sync::RwLock::new(HashMap::new()),
                hbm_handle_map: Mutex::new(HashMap::new()),
                device_mappings: Mutex::default(),
                is_stub: false,
                sched_policy: SchedPolicy::Dynamic,
            }),
        }
    }

    #[test]
    fn quota_reservation_rollback_and_free_preserve_ledger() {
        let shmem: &'static LocalContainerShmem =
            Box::leak(Box::new(unsafe { std::mem::zeroed() }));
        shmem.memory_limit.store(10, Ordering::Release);
        shmem.procs[0]
            .pid
            .store(std::process::id() as i32, Ordering::Release);
        shmem.procs[0].is_active.store(1, Ordering::Release);
        let client = test_client(shmem);

        assert_eq!(client.check_memory_quota(8), 0);
        assert_eq!(ledger_total(shmem), Some(8));
        assert_ne!(client.check_memory_quota(3), 0);
        assert_eq!(ledger_total(shmem), Some(8));

        client.post_alloc_hbm(0x11, 8, 1);
        assert_eq!(ledger_total(shmem), Some(0));
        assert_eq!(client.check_memory_quota(6), 0);
        client.post_alloc_hbm(0x22, 6, 0);
        client.post_free_hbm(0x22, 0);
        assert_eq!(ledger_total(shmem), Some(0));
    }

    /// An orphaned aggregate update cannot strand quota without an owning slot.
    #[test]
    fn stale_aggregate_cannot_hold_or_erase_owned_reservations() {
        let shmem = Box::leak(Box::new(unsafe {
            std::mem::zeroed::<LocalContainerShmem>()
        }));
        shmem.memory_limit.store(10, Ordering::Release);
        shmem.procs[0]
            .pid
            .store(std::process::id() as i32, Ordering::Release);
        // A legacy process may exit after updating this aggregate but before
        // publishing ownership. This value alone must not reserve nine bytes.
        shmem.memory_used.store(9, Ordering::Release);
        let client = test_client(shmem);
        assert_eq!(client.check_memory_quota(8), RT_ERROR_NONE);
        assert_eq!(ledger_total(shmem), Some(8));
        // Conversely, stale low telemetry cannot admit beyond the owned quota.
        shmem.memory_used.store(0, Ordering::Release);
        assert_eq!(client.check_memory_quota(3), RT_ERROR_MEMORY_ALLOCATION);
        assert_eq!(ledger_total(shmem), Some(8));
    }

    #[test]
    fn reclaim_dead_processes_preserves_in_flight_reservations() {
        let shmem: &'static LocalContainerShmem =
            Box::leak(Box::new(unsafe { std::mem::zeroed() }));
        let dead_slot = &shmem.procs[0];
        dead_slot.pid.store(4242, Ordering::Release);
        dead_slot.hbm_used[0].store(4, Ordering::Release);
        dead_slot.hbm_used[1].store(2, Ordering::Release);
        dead_slot.pending_launches.store(1, Ordering::Release);
        dead_slot.is_active.store(1, Ordering::Release);
        shmem.memory_used.store(12, Ordering::Release);

        let reserved = Arc::new(Barrier::new(2));
        let finished = Arc::new(Barrier::new(2));
        let reserve_barrier = Arc::clone(&reserved);
        let finish_barrier = Arc::clone(&finished);
        let reserve_thread = thread::spawn(move || {
            shmem.procs[1].hbm_used[0].store(3, Ordering::SeqCst);
            reserve_barrier.wait();
            finish_barrier.wait();
        });

        // Claim and clear the dead slot while another process publishes a
        // reservation. The live reservation must survive the cleanup.
        reserved.wait();
        assert!(retire_slot(
            dead_slot,
            dead_slot.pid.snapshot(),
            current_process_owner()
        ));
        finished.wait();
        reserve_thread.join().unwrap();

        assert_eq!(ledger_total(shmem), Some(3));
        assert_eq!(dead_slot.pid.load(Ordering::Acquire), 0);
        assert_eq!(dead_slot.hbm_used[0].load(Ordering::Acquire), 0);
        assert_eq!(dead_slot.hbm_used[1].load(Ordering::Acquire), 0);
        assert_eq!(dead_slot.pending_launches.load(Ordering::Acquire), 0);
        assert_eq!(dead_slot.is_active.load(Ordering::Acquire), 0);
    }
    /// Dropping one independently constructed client must retain its sibling's quota.
    #[test]
    fn dropping_client_preserves_shared_process_slot() {
        let shmem = Box::leak(Box::new(unsafe {
            std::mem::zeroed::<LocalContainerShmem>()
        }));
        let pid = std::process::id() as i32;
        shmem.procs[0].pid.store(pid, Ordering::SeqCst);
        shmem.procs[0].is_active.store(1, Ordering::Release);
        shmem.memory_limit.store(10, Ordering::Release);
        let first = test_client(shmem);
        let second = test_client(shmem);
        assert_eq!(first.check_memory_quota(8), 0);
        drop(first);
        assert_eq!(shmem.procs[0].pid.load(Ordering::Acquire), pid);
        assert_eq!(ledger_total(shmem), Some(8));
        assert_ne!(second.check_memory_quota(3), 0);
        drop(second);
        assert_eq!(ledger_total(shmem), Some(8));
    }

    /// Per-card queries include pending bytes and cannot affect another card.
    #[test]
    fn query_preserves_pending_usage_in_independent_card_domains() {
        let first = Box::leak(Box::new(unsafe {
            std::mem::zeroed::<LocalContainerShmem>()
        }));
        let second = Box::leak(Box::new(unsafe {
            std::mem::zeroed::<LocalContainerShmem>()
        }));
        let mib = 1024 * 1024;
        for shmem in [&*first, &*second] {
            shmem.memory_limit.store(1024 * mib, Ordering::Release);
            shmem.procs[0]
                .pid
                .store(std::process::id() as i32, Ordering::SeqCst);
        }
        let client = test_client_on_device(first, 0);
        let other = test_client_on_device(second, 7);
        assert_eq!(client.check_memory_quota(256 * mib), 0);
        assert_eq!(other.check_memory_quota(512 * mib), 0);
        let (free, total) = client.hbm_quota_info().unwrap();
        assert_eq!(total as u64, 1024 * mib);
        assert_eq!(free as u64, (1024 - 256 - 128) * mib);
        assert_eq!(ledger_total(first), Some(256 * mib));
        assert_eq!(ledger_total(second), Some(512 * mib));
        client.post_alloc_hbm(0, 256 * mib, 1);
        assert_eq!(ledger_total(first), Some(0));
        assert_eq!(ledger_total(second), Some(512 * mib));
    }

    /// Both per-slot overflow and cross-slot sum overflow reject without credit.
    #[test]
    fn overflowing_reservations_do_not_wrap() {
        let shmem = Box::leak(Box::new(unsafe {
            std::mem::zeroed::<LocalContainerShmem>()
        }));
        shmem.memory_limit.store(u64::MAX, Ordering::Release);
        shmem.procs[0]
            .pid
            .store(std::process::id() as i32, Ordering::SeqCst);
        shmem.procs[0].hbm_used[0].store(u64::MAX, Ordering::SeqCst);
        let client = test_client(shmem);
        assert_ne!(client.check_memory_quota(1), 0);
        assert_eq!(ledger_total(shmem), Some(u64::MAX));
        shmem.procs[0].hbm_used[0].store(0, Ordering::SeqCst);
        shmem.procs[1].hbm_used[0].store(u64::MAX, Ordering::SeqCst);
        assert_ne!(client.check_memory_quota(1), 0);
        assert_eq!(ledger_total(shmem), Some(u64::MAX));
    }

    /// Native free failure keeps its handle and reservation until a successful retry.
    #[test]
    fn failed_free_keeps_reservation_and_duplicate_free_is_idempotent() {
        let shmem = Box::leak(Box::new(unsafe {
            std::mem::zeroed::<LocalContainerShmem>()
        }));
        shmem.memory_limit.store(10, Ordering::Release);
        let client = test_client(shmem);
        assert_eq!(client.check_memory_quota(6), 0);
        client.post_alloc_hbm(1, 6, 0);
        client.post_free_hbm(1, 1);
        assert_eq!(ledger_total(shmem), Some(6));
        client.post_free_hbm(1, 0);
        client.post_free_hbm(1, 0);
        assert_eq!(ledger_total(shmem), Some(0));
    }

    /// A dead process's slot owns reservations even before post_alloc_hbm runs.
    #[test]
    fn process_death_before_native_completion_is_reclaimable() {
        let shmem = Box::leak(Box::new(unsafe {
            std::mem::zeroed::<LocalContainerShmem>()
        }));
        shmem.memory_limit.store(10, Ordering::Release);
        shmem.procs[0].pid.store(4242, Ordering::SeqCst);
        let client = test_client(shmem);
        assert_eq!(client.check_memory_quota(7), 0);
        assert_eq!(ledger_total(shmem), Some(7));
        assert!(retire_slot(
            &shmem.procs[0],
            shmem.procs[0].pid.snapshot(),
            current_process_owner()
        ));
        assert_eq!(ledger_total(shmem), Some(0));
        assert_eq!(
            SchedulerClient::register_proc_slot(shmem, std::process::id() as i32),
            0
        );
    }
}
