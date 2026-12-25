use std::sync::atomic::Ordering;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64};

pub mod futex;
pub mod setup;

// =========================================================================================
// GLOBAL SHARED MEMORY LAYOUT
// =========================================================================================

pub const MAX_MANAGERS: usize = 64;
// Protocol 7 stores shared timestamps in CLOCK_MONOTONIC microseconds.
pub(crate) const REGISTRY_PROTOCOL: u32 = 0x564e_5037;

#[repr(C)]
pub struct GlobalManagerSlot {
    pub pid: AtomicI32,
    // Uses the former alignment padding; published with is_active under the
    // registry transaction lock. Distinguishes a reused global slot.
    pub generation: AtomicU32,
    pub avg_kernel_time: AtomicU64,
    pub last_heartbeat: AtomicU64, // CLOCK_MONOTONIC microseconds
    pub is_active: AtomicU32,
    // Former padding identifies a dynamic lease without matching a legacy slot on reuse.
    pub dynamic_generation: AtomicU32,
    pub compute_limit: AtomicU64,
}

impl GlobalManagerSlot {
    pub(crate) fn is_dynamic(&self) -> bool {
        let generation = self.dynamic_generation.load(Ordering::Relaxed);
        generation != 0 && generation == self.generation.load(Ordering::Relaxed)
    }

    pub(crate) fn within_recovery_window(&self, now: u64) -> bool {
        heartbeat_is_fresh(
            now,
            self.last_heartbeat.load(Ordering::Acquire),
            crate::config::CALIBRATION_RECOVERY_US,
        )
    }
}

#[repr(C)]
pub struct GlobalRegistry {
    pub lock_owner: AtomicU32,
    // Two former padding words flag outstanding calls and unconfirmed Dynamic retirements.
    pending_low: AtomicU32,
    pub lock_timestamp: AtomicU64,

    pub queue_head: AtomicU32,
    pub queue_tail: AtomicU32,
    // Each former queue entry holds the generation of an unfinished early handoff.
    pub queue: [AtomicU32; MAX_MANAGERS],

    pub slots: [GlobalManagerSlot; MAX_MANAGERS],

    pub signal_counter: AtomicU32,
    pending_high: AtomicU32,
}

impl GlobalRegistry {
    /// Registration, batch close and retirement publish under the registry lock.
    pub(crate) fn set_pending_launches(&self, index: usize, pending: bool) {
        let word = if index < 32 {
            &self.pending_low
        } else {
            &self.pending_high
        };
        let bit = 1 << (index % 32);
        if pending {
            word.fetch_or(bit, Ordering::Relaxed);
        } else {
            word.fetch_and(!bit, Ordering::Relaxed);
        }
    }

    /// A lost Dynamic manager cannot confirm that its surviving workers have drained.
    pub(crate) fn retire_manager(&self, index: usize) {
        let slot = &self.slots[index];
        if slot.is_dynamic() {
            self.set_pending_launches(index, true);
        }
        slot.is_active.store(0, Ordering::Release);
        self.queue[index].store(0, Ordering::Relaxed);
    }

    fn pending_mask(&self) -> u64 {
        u64::from(self.pending_low.load(Ordering::Relaxed))
            | (u64::from(self.pending_high.load(Ordering::Relaxed)) << 32)
    }

    /// Preserve an evicted group's marker until takeover or the end of its election window.
    pub(crate) fn recovering(&self, index: usize, now: u64) -> bool {
        let slot = &self.slots[index];
        self.pending_mask() & (1 << index) != 0
            && slot.is_dynamic()
            && slot.within_recovery_window(now)
    }

    pub(crate) fn has_pending_launches(&self) -> bool {
        let mut mask = self.pending_mask();
        while mask != 0 {
            let idx = mask.trailing_zeros() as usize;
            let slot = &self.slots[idx];
            if slot.is_dynamic()
                && (slot.is_active.load(Ordering::Acquire) == 1
                    || slot.within_recovery_window(monotonic_time_us()))
            {
                return true;
            }
            self.set_pending_launches(idx, false);
            mask &= mask - 1;
        }
        false
    }
}

// =========================================================================================
// LOCAL SHARED MEMORY LAYOUT
// =========================================================================================

pub const MAX_WORKERS: usize = 32;
pub const MAX_PROCESSES: usize = 64;
pub const NPU_DEVICE_MAX: usize = 8;

pub type LocalState = u32;

pub const STATE_IDLE: LocalState = 0;
pub const STATE_RUNNING: LocalState = 1;
pub const STATE_MEASURING: LocalState = 2;

/// A single atomic word holds the closed flag, 42-bit batch ID and 21-bit balance.
#[repr(transparent)]
#[derive(Debug)]
pub struct NormalTokens(AtomicU64);

impl NormalTokens {
    const CLOSED: u64 = 1 << 63;
    pub const MAX_TOKENS: u64 = (1 << 21) - 1;
    pub const MAX_BATCH: u64 = (Self::CLOSED - 1) >> 21;

    pub fn remaining(&self) -> u64 {
        self.snapshot() & Self::MAX_TOKENS
    }

    /// Publish a strictly newer batch. Only the elected manager may call this,
    /// while holding the registry transaction and before publishing RUNNING.
    pub fn open(&self, batch: u64, tokens: u64) -> bool {
        if batch == 0 || batch > Self::MAX_BATCH || tokens > Self::MAX_TOKENS {
            return false;
        }
        let mut current = self.0.load(Ordering::Acquire);
        loop {
            if batch <= (current & !Self::CLOSED) >> 21 {
                return false;
            }
            match self.0.compare_exchange_weak(
                current,
                (batch << 21) | tokens,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(observed) => current = observed,
            }
        }
    }

    /// Closing also invalidates an empty grant whose last reservation could still be canceled.
    pub fn close(&self) -> u64 {
        self.0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| {
                Some((word & !Self::MAX_TOKENS) | Self::CLOSED)
            })
            .unwrap()
            & Self::MAX_TOKENS
    }

    /// Return one unsubmitted reservation while its original grant is still open.
    pub(crate) fn cancel(&self, batch: u64) -> bool {
        self.0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| {
                (batch != 0
                    && word & Self::CLOSED == 0
                    && word >> 21 == batch
                    && word & Self::MAX_TOKENS < Self::MAX_TOKENS)
                    .then(|| word + 1)
            })
            .is_ok()
    }

    pub fn snapshot(&self) -> u64 {
        self.0.load(Ordering::Acquire) & !Self::CLOSED
    }

    pub fn try_acquire(&self, snapshot: u64, batch: u64) -> bool {
        batch != 0
            && snapshot >> 21 == batch
            && snapshot & Self::MAX_TOKENS != 0
            && self
                .0
                .compare_exchange(snapshot, snapshot - 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }
}

#[repr(C)]
#[derive(Debug)]
pub struct LocalWorkerReport {
    pub batch_id: AtomicU64,
    // The high bits identify the clock without changing the shared-memory layout.
    pub cpu_start_us: AtomicU64,
    pub duration_us: AtomicU64,
    pub occupied: AtomicU32,
    pub pid: AtomicI32,
}

pub(crate) const REPORT_DEVICE_CLOCK: u64 = 1 << 63;
pub(crate) const REPORT_ELAPSED_ONLY: u64 = 1 << 62;
pub(crate) const REPORT_CLOCK_MASK: u64 = REPORT_DEVICE_CLOCK | REPORT_ELAPSED_ONLY;

/// One atomic owner lets a reaper distinguish separate lifetimes of a reused
/// PID. The low word is still the signed PID read by the device plugin.
#[repr(transparent)]
#[derive(Debug)]
pub struct ProcessOwner(AtomicU64);

impl ProcessOwner {
    pub(crate) fn encode(pid: i32, start_ticks: u32) -> u64 {
        u64::from(pid as u32) | (u64::from(start_ticks) << 32)
    }

    pub(crate) fn pid(owner: u64) -> i32 {
        owner as i32
    }

    pub(crate) fn start_ticks(owner: u64) -> u32 {
        (owner >> 32) as u32
    }

    pub(crate) fn snapshot(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }

    pub fn load(&self, order: Ordering) -> i32 {
        Self::pid(self.0.load(order))
    }

    pub(crate) fn publish(&self, owner: u64) {
        self.0.store(owner, Ordering::SeqCst);
    }

    pub(crate) fn replace(&self, old: u64, new: u64) -> bool {
        self.0
            .compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    #[cfg(test)]
    pub(crate) fn store(&self, pid: i32, order: Ordering) {
        self.0.store(Self::encode(pid, 0), order);
    }
}

#[repr(C)]
#[derive(Debug)]
pub struct ProcessSlot {
    pub pid: ProcessOwner, // container PID and lifetime; zero = free
    pub hbm_used: [AtomicU64; NPU_DEVICE_MAX], // per-device HBM bytes
    pub is_active: AtomicU32, // 1 = registered
    // Former tail padding counts Dynamic submissions across contexts and batches.
    pub pending_launches: AtomicU32,
}

// The device-plugin monitor reads ProcessSlot by hardcoded byte offsets; lock the layout
// so a field change fails the build here instead of corrupting its readings.
const _: () = {
    assert!(std::mem::size_of::<ProcessSlot>() == 80);
    assert!(std::mem::offset_of!(ProcessSlot, pid) == 0);
    assert!(std::mem::offset_of!(ProcessSlot, hbm_used) == 8);
    assert!(std::mem::offset_of!(ProcessSlot, is_active) == 72);
    assert!(std::mem::offset_of!(ProcessSlot, pending_launches) == 76);
};

#[repr(C)]
#[derive(Debug)]
pub struct LocalContainerShmem {
    pub memory_limit: AtomicU64,
    pub memory_used: AtomicU64,
    pub compute_limit: AtomicU64,

    pub state: AtomicU32,
    // Former alignment padding. Nonzero commits this local domain configuration.
    pub policy_id: AtomicU32,
    pub batch_id: AtomicU64,

    pub tokens_remaining: NormalTokens,

    pub active_workers: AtomicU32,
    pub reported_count: AtomicU32,

    pub reports: [LocalWorkerReport; MAX_WORKERS],

    pub procs: [ProcessSlot; MAX_PROCESSES],

    pub manager_pid: AtomicI32, // elected manager's container PID; 0 = none
    pub manager_generation: AtomicU32, // former padding; fences a replaced manager
    pub manager_heartbeat: AtomicU64, // manager heartbeat (us); stale => eligible for takeover
    pub manager_global_idx: AtomicI32, // global slot the manager holds (for takeover reclaim)
    pub initialized: AtomicU32, // manager published resource configuration

    // Append only: the monitor's existing reports/procs offsets remain stable.
    pub overdraft_pool: crate::overdraft::OverdraftPool,
    pub overdraft_limit: AtomicU32,
    pub overdraft_timeout_us: AtomicU64,
    pub overdraft_poll_interval_us: AtomicU64,

    // Append only: keep report/process/overdraft offsets used by monitors stable.
    // A worker writes its monotonic entry timestamp before device synchronization;
    // the report's release-store of batch_id publishes it with the completed report.
    pub measurement_started_us: [AtomicU64; MAX_WORKERS],

    // The report batch release-store publishes this count with its duration.
    // Only successful post-checked admissions contribute, never retired tickets.
    pub admitted_tokens: [AtomicU64; MAX_WORKERS],
}

impl LocalContainerShmem {
    pub(crate) fn has_pending_launches(&self) -> bool {
        self.procs
            .iter()
            .any(|slot| slot.pending_launches.load(Ordering::Acquire) != 0)
    }
}

const _: () = {
    assert!(MAX_MANAGERS == 64);
    assert!(std::mem::size_of::<GlobalManagerSlot>() == 40);
    assert!(std::mem::size_of::<GlobalRegistry>() == 2848);
    assert!(std::mem::offset_of!(GlobalRegistry, lock_timestamp) == 8);
    assert!(std::mem::offset_of!(GlobalRegistry, queue) == 24);
    assert!(std::mem::offset_of!(GlobalRegistry, signal_counter) == 2840);
    assert!(std::mem::size_of::<LocalContainerShmem>() == 6768);
    assert!(std::mem::size_of::<NormalTokens>() == 8);
    assert!(std::mem::offset_of!(LocalContainerShmem, policy_id) == 28);
    assert!(std::mem::offset_of!(LocalContainerShmem, tokens_remaining) == 40);
    assert!(std::mem::offset_of!(GlobalManagerSlot, compute_limit) == 32);
    assert!(std::mem::offset_of!(LocalContainerShmem, compute_limit) == 16);
    assert!(std::mem::offset_of!(LocalContainerShmem, reports) == 56);
    assert!(std::mem::offset_of!(LocalContainerShmem, overdraft_pool) == 6224);
    assert!(std::mem::offset_of!(LocalContainerShmem, procs) == 1080);
    assert!(std::mem::offset_of!(LocalContainerShmem, manager_generation) == 6204);
    assert!(std::mem::offset_of!(LocalContainerShmem, measurement_started_us) == 6256);
    assert!(std::mem::offset_of!(LocalContainerShmem, admitted_tokens) == 6512);
};

/// Comparable across processes in the same Linux time namespace.
/// Zero means no usable timestamp; callers must reject that timing sample.
pub fn monotonic_time_us() -> u64 {
    let mut time: libc::timespec = unsafe { std::mem::zeroed() };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) } != 0 {
        return 0;
    }
    u64::try_from(time.tv_sec)
        .ok()
        .and_then(|seconds| seconds.checked_mul(1_000_000))
        .and_then(|micros| micros.checked_add(time.tv_nsec as u64 / 1000))
        .unwrap_or(0)
}

pub(crate) fn heartbeat_is_fresh(now: u64, heartbeat: u64, timeout: u64) -> bool {
    heartbeat != 0 && now.checked_sub(heartbeat).is_some_and(|age| age <= timeout)
}

#[cfg(test)]
#[test]
fn heartbeat_rejects_missing_future_and_expired_timestamps() {
    assert!(heartbeat_is_fresh(120, 100, 20));
    assert!(!heartbeat_is_fresh(121, 100, 20));
    assert!(!heartbeat_is_fresh(99, 100, 20));
    assert!(!heartbeat_is_fresh(0, 100, 20));
    assert!(!heartbeat_is_fresh(10, 0, 20));
}

#[cfg(test)]
mod normal_token_tests {
    use super::*;

    #[test]
    fn cancellation_cannot_reopen_or_credit_a_replacement_grant() {
        let pool = NormalTokens(AtomicU64::new(0));
        assert!(pool.open(42, 1));
        assert!(pool.try_acquire(pool.snapshot(), 42));
        assert!(pool.cancel(42));
        assert_eq!(pool.remaining(), 1);
        assert!(pool.try_acquire(pool.snapshot(), 42));
        assert_eq!(pool.close(), 0);
        assert!(!pool.cancel(42));
        assert_eq!(pool.remaining(), 0);
        assert!(pool.open(43, 2));
        assert!(!pool.cancel(42));
        assert_eq!(pool.remaining(), 2);
    }

    #[test]
    fn normal_tokens_match_reference_across_operation_sequences() {
        // Enumerate state transitions including close, newer batches and a
        // delayed worker attempting to spend its previously read snapshot.
        const ACTIONS: u32 = 6;
        const DEPTH: u32 = 7;
        for sequence in 0..ACTIONS.pow(DEPTH) {
            let pool = NormalTokens(AtomicU64::new(0));
            let (mut batch, mut balance) = (0u64, 0u64);
            let (mut saved, mut saved_batch) = (0u64, 0u64);
            let mut actions = sequence;
            for _ in 0..DEPTH {
                let action = actions % ACTIONS;
                actions /= ACTIONS;
                match action {
                    0 | 1 => {
                        let next = batch + 1;
                        let tokens = u64::from(action);
                        assert!(pool.open(next, tokens), "sequence {sequence}");
                        batch = next;
                        balance = tokens;
                    }
                    2 => {
                        assert_eq!(pool.close(), balance, "sequence {sequence}");
                        balance = 0;
                    }
                    3 => {
                        saved = pool.snapshot();
                        saved_batch = batch;
                    }
                    4 => {
                        let expected = saved_batch != 0
                            && saved_batch == batch
                            && saved & NormalTokens::MAX_TOKENS == balance
                            && balance != 0;
                        assert_eq!(
                            pool.try_acquire(saved, saved_batch),
                            expected,
                            "sequence {sequence}"
                        );
                        if expected {
                            balance -= 1;
                        }
                    }
                    _ => {
                        assert!(!pool.open(batch, 1), "sequence {sequence}");
                    }
                }
                assert_eq!(pool.remaining(), balance, "sequence {sequence}");
                assert_eq!(pool.snapshot() >> 21, batch, "sequence {sequence}");
            }
        }
    }

    #[test]
    fn stale_snapshot_cannot_spend_equal_balance_in_a_new_batch() {
        let pool = NormalTokens(AtomicU64::new(0));
        assert!(pool.open(42, 1));
        let old = pool.snapshot();
        assert_eq!(pool.close(), 1);
        assert!(pool.open(43, 1));
        assert!(!pool.try_acquire(old, 42));
        assert_eq!(
            pool.remaining(),
            1,
            "no conservative loss of the new batch's ticket"
        );
        let fresh = pool.snapshot();
        assert!(
            !pool.try_acquire(fresh, 42),
            "a new snapshot cannot use an old context"
        );
        assert!(pool.try_acquire(fresh, 43));
        assert_eq!(pool.remaining(), 0);
        assert!(!pool.try_acquire(fresh, 43));
    }

    #[test]
    fn closed_and_exhausted_batches_cannot_reopen_or_wrap() {
        let pool = NormalTokens(AtomicU64::new(0));
        assert!(!pool.try_acquire(0, 0));
        assert!(!pool.open(0, 1));
        assert!(!pool.open(1, NormalTokens::MAX_TOKENS + 1));
        assert!(pool.open(1, 1));
        let old = pool.snapshot();
        pool.close();
        assert!(!pool.try_acquire(old, 1));
        assert!(!pool.open(1, 1), "closing must retain the batch identity");
        assert!(pool.open(NormalTokens::MAX_BATCH, NormalTokens::MAX_TOKENS));
        assert!(pool.try_acquire(pool.snapshot(), NormalTokens::MAX_BATCH));
        assert_eq!(pool.close(), NormalTokens::MAX_TOKENS - 1);
        assert!(!pool.open(NormalTokens::MAX_BATCH + 1, 1));
        assert!(!pool.open(1, 1));
        assert_eq!(pool.remaining(), 0);
    }
}
