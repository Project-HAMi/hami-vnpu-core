use crate::registry_lock::{RegistryGuard, RegistryLock};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use log::{debug, info, warn};

const DCMI_UPDATE_INTERVAL_SECS: u64 = 5;
const DCMI_QUERY_TIMEOUT_SECS: u64 = 2;
const REAP_INTERVAL_SECS: u64 = 2;

/// Use the same process-slot retirement protocol as quota admission.
fn reap_dead_slots(local: &LocalContainerShmem) {
    crate::worker::reclaim_dead_process_slots(local);
}

// A targeted helper emits device zero for the selected physical card. Hardware
// samples are diagnostic: never overwrite a live or in-flight hook reservation.
fn observe_snapshot(
    local: &LocalContainerShmem,
    physical: Option<u32>,
    records: &[crate::dcmi_protocol::Record],
) -> usize {
    let mut matched = 0;
    for record in records {
        for slot in &local.procs {
            if slot.pid.load(Ordering::Acquire) == record.pid {
                debug!(
                    "[DCMI physical:{physical:?} device:{} PID:{}] hardware={} hook={} bytes",
                    record.device,
                    record.pid,
                    record.bytes,
                    slot.hbm_used[record.device].load(Ordering::Acquire)
                );
                matched += 1;
            }
        }
    }
    matched
}

use crate::config::{ManagerConfig, SchedPolicy};
use crate::shmem::{
    GlobalRegistry, LocalContainerShmem, MAX_MANAGERS, MAX_WORKERS, REPORT_CLOCK_MASK,
    REPORT_DEVICE_CLOCK, REPORT_ELAPSED_ONLY, STATE_IDLE, STATE_MEASURING, STATE_RUNNING, futex,
    heartbeat_is_fresh, monotonic_time_us,
};

const GLOBAL_WATCHDOG_TIMEOUT_US: u64 = 1_000_000;
const GLOBAL_WAIT_POLL_US: u64 = 10_000;
const STALE_MANAGER_US: u64 = 3_000_000;
// Cap a complete run/rest period without changing ordinary 500us seed budgets.
const MAX_RUN_US: u64 = 5_000_000;
const NO_PROGRESS_US: u64 = 5_000;
const CALIBRATION_INTERVAL: u64 = 16;
const WARMUP_SAMPLES: u32 = 6;
// How long the manager waits in MEASURING for workers to report.
// Was 50ms, which was too short when kernels take hundreds of ms; make it longer
// and also extend dynamically in the run loop.
const LOCAL_REPORT_GRACE_MS: u64 = 500;
const MIN_TOKENS: u64 = 1;
const MAX_TOKENS: u64 = 2_000_000;
const _: () = assert!(MAX_TOKENS <= crate::shmem::NormalTokens::MAX_TOKENS);
// Seed per-manager average; used both locally and when registering in the global scoreboard.
const DEFAULT_AVG_US: u64 = 500;

const MB_TO_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy)]
struct SharePlan {
    tokens: u64,
    time_limit_us: u64,
    expected_run_us: u64,
    rest_wait_us: u64,
    #[allow(dead_code)]
    anchor_speed_us: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BatchMode {
    Exclusive,
    EqualOverlap,
    WeightedOverlap,
}

struct LocalBatch {
    id: u64,
    overdraft_round: Option<u32>,
    mode: BatchMode,
    skip_sample: bool,
}

pub struct ContainerManager {
    global: &'static GlobalRegistry,
    local: &'static LocalContainerShmem,
    my_pid: i32,
    my_global_idx: Option<usize>,
    physical_device_id: Option<u32>,
    current_avg_us: u64,
    compute_limit: f64,
    token_scale: f64,
    ema_alpha: f64,
    sched_policy: SchedPolicy,
    next_run_not_before: Option<Instant>,
    generation: u32,
    registry: Arc<RegistryLock>,
    stopped: Arc<AtomicBool>,
}

fn finite_tuning(name: &str, default: f64, invalid: f64) -> f64 {
    match std::env::var(name) {
        Ok(raw) => raw
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .unwrap_or(invalid),
        Err(std::env::VarError::NotPresent) => default,
        Err(std::env::VarError::NotUnicode(_)) => invalid,
    }
}

impl ContainerManager {
    pub fn new(
        global: &'static GlobalRegistry,
        local: &'static LocalContainerShmem,
        pid: i32,
        config: ManagerConfig,
        registry: Arc<RegistryLock>,
        generation: u32,
    ) -> Option<Self> {
        Self::new_with_predecessor(global, local, pid, config, registry, generation, None)
    }

    /// The supervisor holds the registry lock across election and publication.
    pub(crate) fn new_with_predecessor(
        global: &'static GlobalRegistry,
        local: &'static LocalContainerShmem,
        pid: i32,
        config: ManagerConfig,
        registry: Arc<RegistryLock>,
        generation: u32,
        predecessor: Option<usize>,
    ) -> Option<Self> {
        let idx = if config.sched_policy.is_time_sliced() {
            Some(Self::register_global_slot(
                global,
                pid,
                generation,
                config.sched_policy,
                predecessor,
            )?)
        } else {
            None
        };

        let token_scale = finite_tuning("NPU_TOKEN_SCALE", 100.0, 1.0).max(0.1);
        let ema_alpha = finite_tuning("NPU_AVG_ALPHA", 0.7, 0.7).clamp(0.05, 0.95);
        let sched_policy = config.sched_policy;

        // default value
        let compute_limit = f64::from(config.compute_limit);
        let compute_description = config.spatial_groups.map_or_else(
            || format!("{compute_limit}%"),
            |groups| format!("{groups} core groups"),
        );
        let memory_limit = config.memory_limit_mb;
        local.overdraft_pool.close();
        local.overdraft_limit.store(
            if sched_policy == SchedPolicy::Overdraft {
                config.overdraft.limit
            } else {
                0
            },
            Ordering::Relaxed,
        );
        local
            .overdraft_timeout_us
            .store(config.overdraft.timeout_us, Ordering::Relaxed);
        local
            .overdraft_poll_interval_us
            .store(config.overdraft.poll_interval_us, Ordering::Relaxed);

        info!(
            "[Manager] Global compute slot: {:?} (PID: {}). Compute limit: {}, Memory limit: {} MB, Policy: {}",
            idx,
            pid,
            compute_description,
            memory_limit,
            sched_policy.as_str()
        );

        // Write our priority to the global slot so other pods can calculate compute share
        if let Some(idx) = idx {
            global.set_pending_launches(
                idx,
                sched_policy == SchedPolicy::Dynamic && local.has_pending_launches(),
            );
            global.slots[idx]
                .compute_limit
                .store(compute_limit as u64, Ordering::Release);
        } else {
            local.tokens_remaining.close();
            local.active_workers.store(0, Ordering::Relaxed);
            local.reported_count.store(0, Ordering::Relaxed);
            local.state.store(STATE_IDLE, Ordering::Release);
        }

        let memory_limit_bytes = memory_limit.saturating_mul(MB_TO_BYTES);

        local
            .memory_limit
            .store(memory_limit_bytes, Ordering::Relaxed);
        // Fresh mappings are zeroed already. A takeover clears readiness but
        // must preserve the live process ledger and its compatibility metric.
        local
            .compute_limit
            .store(config.shared_compute_limit(), Ordering::Relaxed);
        local
            .manager_global_idx
            .store(idx.map_or(-1, |idx| idx as i32), Ordering::Release);
        local.initialized.store(1, Ordering::Release);

        Some(Self {
            global,
            local,
            my_pid: pid,
            my_global_idx: idx,
            physical_device_id: config.physical_device_id,
            current_avg_us: DEFAULT_AVG_US,
            compute_limit,
            token_scale,
            ema_alpha,
            sched_policy,
            next_run_not_before: None,
            generation,
            registry,
            stopped: Arc::new(AtomicBool::new(false)),
        })
    }

    fn register_global_slot(
        global: &'static GlobalRegistry,
        pid: i32,
        generation: u32,
        policy: SchedPolicy,
        predecessor: Option<usize>,
    ) -> Option<usize> {
        let now = monotonic_time_us();
        for (i, slot) in global.slots.iter().enumerate() {
            let available = match predecessor {
                Some(previous) => previous == i,
                None if slot.is_active.load(Ordering::Acquire) == 0 => !global.recovering(i, now),
                None if slot.is_dynamic() => !slot.within_recovery_window(now),
                None => !heartbeat_is_fresh(
                    now,
                    slot.last_heartbeat.load(Ordering::Acquire),
                    STALE_MANAGER_US,
                ),
            };
            if available {
                slot.pid.store(pid, Ordering::Relaxed);
                slot.generation.store(generation, Ordering::Relaxed);
                slot.dynamic_generation.store(
                    if policy == SchedPolicy::Dynamic {
                        generation
                    } else {
                        0
                    },
                    Ordering::Relaxed,
                );
                slot.avg_kernel_time
                    .store(DEFAULT_AVG_US, Ordering::Relaxed);
                slot.last_heartbeat.store(now, Ordering::Relaxed);
                global.queue[i].store(0, Ordering::Relaxed);
                slot.is_active.store(1, Ordering::Release);
                return Some(i);
            }
        }
        warn!("Global registry full ({} managers)", MAX_MANAGERS);
        None
    }

    fn owns_local_lease(&self) -> bool {
        self.local.manager_pid.load(Ordering::Acquire) == self.my_pid
            && self.local.manager_generation.load(Ordering::Acquire) == self.generation
    }

    fn is_current(&self) -> bool {
        let Some(index) = self.my_global_idx else {
            return self.owns_local_lease()
                && self.local.manager_global_idx.load(Ordering::Acquire) == -1;
        };
        let slot = &self.global.slots[index];
        self.owns_local_lease()
            && self.local.manager_global_idx.load(Ordering::Acquire) == index as i32
            && slot.is_active.load(Ordering::Acquire) != 0
            && slot.pid.load(Ordering::Acquire) == self.my_pid
            && slot.generation.load(Ordering::Acquire) == self.generation
    }

    fn transaction(&self) -> Option<RegistryGuard<'_>> {
        let guard = self.registry.lock().ok()?;
        self.is_current().then_some(guard)
    }

    fn has_turn(&self) -> bool {
        self.my_global_idx
            .is_some_and(|index| self.global.lock_owner.load(Ordering::Acquire) == index as u32)
    }

    pub fn run(&mut self) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        // Background collectors stop when this lease is replaced.
        self.start_collectors();
        if !self.sched_policy.is_time_sliced() {
            while self.update_heartbeat() {
                thread::sleep(Duration::from_millis(200));
            }
            return;
        }
        let mut samples = 0u32;
        while !self.stopped.load(Ordering::Acquire)
            && self.honor_fixed_rest_wait()
            && self.wait_for_global_turn()
        {
            let plan = self.calculate_fair_share();
            let Ok(batch) = self.start_next_batch(plan.tokens) else {
                break;
            };
            let (duration, tokens) = self.measure_local_batch(&plan, &batch);
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
            if duration != 0
                && (batch.mode != BatchMode::WeightedOverlap || samples < WARMUP_SAMPLES)
            {
                self.update_local_stats(duration, tokens);
                samples = samples.saturating_add(1);
            }
            self.schedule_rest_wait(plan.rest_wait_us);
            if batch.mode == BatchMode::Exclusive && !self.pass_baton() {
                break;
            }
        }
    }

    fn start_collectors(&self) {
        let local = self.local;
        let stopped = self.stopped.clone();
        let pid = self.my_pid;
        let generation = self.generation;
        thread::spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                thread::sleep(Duration::from_secs(REAP_INTERVAL_SECS));
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                if local.manager_pid.load(Ordering::Acquire) != pid
                    || local.manager_generation.load(Ordering::Acquire) != generation
                {
                    break;
                }
                // Process retirement CASes the observed PID lifetime. A lease
                // change during this scan cannot reclaim a live owner's slot.
                // Keep procfs I/O outside scheduler transactions.
                reap_dead_slots(local);
            }
        });
        let local = self.local;
        let stopped = self.stopped.clone();
        let physical_device_id = self.physical_device_id;
        let Some(helper) = crate::dcmi::helper_path().filter(|path| path.is_file()) else {
            warn!(
                "[Manager] vnpu-dcmi helper unavailable; hardware refresh disabled, hook accounting remains active"
            );
            return;
        };
        thread::spawn(move || {
            let mut collector = crate::dcmi::Collector::default();
            while !stopped.load(Ordering::Acquire) {
                thread::sleep(Duration::from_secs(DCMI_UPDATE_INTERVAL_SECS));
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                let snapshot = match collector.snapshot_for_device(
                    &helper,
                    Duration::from_secs(DCMI_QUERY_TIMEOUT_SECS),
                    &stopped,
                    physical_device_id,
                ) {
                    Ok(snapshot) => {
                        debug!(
                            "[Manager] DCMI snapshot received: {} records",
                            snapshot.len()
                        );
                        snapshot
                    }
                    Err(error) => {
                        warn!("[Manager] DCMI snapshot failed: {error}");
                        continue;
                    }
                };
                if stopped.load(Ordering::Acquire)
                    || local.manager_pid.load(Ordering::Acquire) != pid
                    || local.manager_generation.load(Ordering::Acquire) != generation
                {
                    break;
                }
                // Diagnostic output does not mutate the ledger or scheduler.
                observe_snapshot(local, physical_device_id, &snapshot);
            }
        });
    }

    fn pending_handoff(&self, index: usize) -> bool {
        let pending = self.global.queue[index].load(Ordering::Relaxed);
        let slot = &self.global.slots[index];
        pending != 0
            && pending == slot.generation.load(Ordering::Relaxed)
            && pending == slot.dynamic_generation.load(Ordering::Relaxed)
    }

    /// An unfinished handoff keeps its own watchdog even when the turn changes hands.
    fn retire_stale_handoff_locked(&self, index: usize, now: u64) -> bool {
        let slot = &self.global.slots[index];
        if heartbeat_is_fresh(
            now,
            slot.last_heartbeat.load(Ordering::Acquire),
            GLOBAL_WATCHDOG_TIMEOUT_US,
        ) || !self.pending_handoff(index)
        {
            return false;
        }
        self.global.retire_manager(index);
        true
    }

    fn wait_for_global_turn(&self) -> bool {
        let Some(my_idx) = self.my_global_idx else {
            return false;
        };
        loop {
            let signal = {
                let Some(_guard) = self.transaction() else {
                    return false;
                };
                self.heartbeat_locked();
                if self.has_turn() {
                    return true;
                }
                let owner = self.global.lock_owner.load(Ordering::Acquire) as usize;
                let now = monotonic_time_us();
                let active = owner < MAX_MANAGERS
                    && self.global.slots[owner].is_active.load(Ordering::Acquire) == 1
                    && !self.retire_stale_handoff_locked(owner, now);
                let stale = !heartbeat_is_fresh(
                    now,
                    self.global.lock_timestamp.load(Ordering::Acquire),
                    GLOBAL_WATCHDOG_TIMEOUT_US,
                );
                if !active || stale {
                    if active {
                        self.global.retire_manager(owner);
                    }
                    self.global
                        .lock_owner
                        .store(my_idx as u32, Ordering::Release);
                    self.heartbeat_locked();
                    return true;
                }
                self.global.signal_counter.load(Ordering::Acquire)
            };
            futex::wait_timeout(&self.global.signal_counter, signal, GLOBAL_WAIT_POLL_US);
        }
    }

    fn pass_baton(&self) -> bool {
        let Some(my_idx) = self.my_global_idx else {
            return false;
        };
        let Some(_guard) = self.transaction() else {
            return false;
        };
        if !self.has_turn() {
            return false;
        }
        // A fixed-share rest never holds the global turn. State 2 means a live,
        // resting manager; waiting heartbeats keep that slot from being reclaimed.
        if self.next_run_not_before.is_some() {
            self.global.slots[my_idx]
                .is_active
                .store(2, Ordering::Release);
        }
        self.pass_baton_locked(my_idx);
        true
    }

    fn pass_baton_locked(&self, my_idx: usize) {
        let now = monotonic_time_us();
        let mut next = MAX_MANAGERS;
        // Slots already form a bounded set: round-robin scanning needs no queue
        // entries that can be duplicated or left behind after manager takeover.
        for offset in 1..=MAX_MANAGERS {
            let index = (my_idx + offset) % MAX_MANAGERS;
            let slot = &self.global.slots[index];
            if slot.is_active.load(Ordering::Acquire) == 0
                || self.retire_stale_handoff_locked(index, now)
            {
                continue;
            }
            if !heartbeat_is_fresh(
                now,
                slot.last_heartbeat.load(Ordering::Acquire),
                STALE_MANAGER_US,
            ) {
                self.global.retire_manager(index);
            } else if slot.is_active.load(Ordering::Acquire) == 1 {
                next = index;
                break;
            }
        }
        self.global.lock_timestamp.store(now, Ordering::Relaxed);
        self.global.lock_owner.store(next as u32, Ordering::Release);
        self.global.signal_counter.fetch_add(1, Ordering::Release);
        futex::wake_all(&self.global.signal_counter);
    }

    fn calculate_fair_share(&self) -> SharePlan {
        // Anchor is the slowest active; never let it fall below 1us to preserve relativity.
        let mut anchor_speed_us = 1u64;
        let mut highest_priority = self.compute_limit.max(1.0);

        for slot in self.global.slots.iter() {
            if slot.is_active.load(Ordering::Relaxed) == 1 {
                highest_priority =
                    highest_priority.max(slot.compute_limit.load(Ordering::Relaxed) as f64);
                let time = slot.avg_kernel_time.load(Ordering::Relaxed);
                if time > anchor_speed_us {
                    anchor_speed_us = time;
                }
            }
        }

        let my_time = self.current_avg_us.max(1);
        // Resource validation guarantees an integer percentage in [1, 100].
        let group = self.dynamic_group();
        let scale = group.map_or(self.token_scale, |(count, _)| {
            self.token_scale * 100.0 / (count as f64 * highest_priority)
        });
        let prio_for_tokens = self.compute_limit;

        // Base tokens before scaling (used for time budgeting and averaging).
        // Formula: tokens = priority * (anchor / my_time)
        let raw_tokens = prio_for_tokens * (anchor_speed_us as f64 / my_time as f64);
        let mut base_tokens = raw_tokens.ceil() as u64;
        base_tokens = base_tokens.clamp(MIN_TOKENS, MAX_TOKENS);

        // Apply scaling for how many tokens we allow to launch.
        let mut tokens = if group.is_some() {
            (raw_tokens * scale).ceil() as u64
        } else {
            (base_tokens as f64 * scale) as u64
        };
        tokens = tokens.clamp(MIN_TOKENS, MAX_TOKENS);

        let priority_span = if self.sched_policy.is_fixed() {
            100.0
        } else {
            highest_priority
        };
        let unbounded_unit = anchor_speed_us as f64 * scale;
        let unit_us = unbounded_unit.min(MAX_RUN_US as f64 / priority_span);
        if unit_us < unbounded_unit {
            tokens = ((prio_for_tokens * unit_us / my_time as f64).ceil() as u64)
                .clamp(MIN_TOKENS, MAX_TOKENS);
        }
        let expected_run_us = tokens.saturating_mul(my_time).min(MAX_RUN_US);
        let timeout_us = expected_run_us
            .saturating_add(expected_run_us / 2)
            .saturating_add(50_000)
            .min(MAX_RUN_US);

        // Compute an off-duty window so the runtime/wait ratio depends on priority only.
        let rest_wait_us = if self.sched_policy.is_fixed() {
            // User-requested: rest = (100 - p) * (anchor * scale)
            let p = self.compute_limit.clamp(1.0, 100.0);
            let wait = ((100.0 - p) * unit_us).round();
            wait.clamp(0.0, MAX_RUN_US as f64) as u64
        } else {
            0
        };

        debug!(
            "[Sched] Anchor: {}us, MyAvg: {}us, ComputeLimit: {}, BaseTokens: {}, Scale: {}, FinalTokens: {}, Timeout: {}ms, Rest: {}ms",
            anchor_speed_us,
            my_time,
            self.compute_limit,
            base_tokens,
            scale,
            tokens,
            timeout_us / 1000,
            rest_wait_us / 1000
        );

        SharePlan {
            tokens,
            time_limit_us: timeout_us,
            expected_run_us: expected_run_us.max(1),
            rest_wait_us,
            anchor_speed_us,
        }
    }

    fn start_next_batch(&self, tokens: u64) -> Result<LocalBatch, ()> {
        let batch = self
            .local
            .batch_id
            .load(Ordering::Acquire)
            .wrapping_add(1)
            .max(1);
        self.start_local_batch(batch, tokens)
    }

    /// A resting fixed manager or a lease without a matching dynamic marker keeps turns exclusive.
    fn dynamic_group(&self) -> Option<(usize, bool)> {
        let mut peers = 0;
        let mut unequal = false;
        for slot in &self.global.slots {
            if slot.is_active.load(Ordering::Acquire) != 0 {
                if !slot.is_dynamic() {
                    return None;
                }
                let weight = slot.compute_limit.load(Ordering::Relaxed);
                unequal |= weight != self.compute_limit as u64;
                peers += 1;
            }
        }
        (peers > 1).then_some((peers, unequal))
    }

    /// Retry the decision after retiring a peer so the new pending marker applies immediately.
    fn overlapping_peer_locked(&self, my_idx: usize) -> bool {
        let now = monotonic_time_us();
        self.global.slots.iter().enumerate().any(|(idx, slot)| {
            if idx == my_idx
                || slot.is_active.load(Ordering::Relaxed) != 1
                || !self.pending_handoff(idx)
            {
                return false;
            }
            self.retire_stale_handoff_locked(idx, now);
            true
        })
    }

    /// Unequal groups periodically measure an isolated batch to avoid charging peers' contention.
    fn start_local_batch(&self, batch_id: u64, tokens: u64) -> Result<LocalBatch, ()> {
        let my_idx = self.my_global_idx.ok_or(())?;
        let (_guard, mode, skip_sample) = loop {
            let guard = self.transaction().ok_or(())?;
            if !self.has_turn() {
                return Err(());
            }
            let pending = self.global.has_pending_launches();
            let mode = match self.dynamic_group() {
                Some((_, false)) => BatchMode::EqualOverlap,
                Some((_, true)) if pending || !batch_id.is_multiple_of(CALIBRATION_INTERVAL) => {
                    BatchMode::WeightedOverlap
                }
                _ if !self.overlapping_peer_locked(my_idx) => BatchMode::Exclusive,
                _ => {
                    self.heartbeat_locked();
                    drop(guard);
                    thread::sleep(Duration::from_micros(200));
                    continue;
                }
            };
            break (guard, mode, pending);
        };
        self.local.state.store(STATE_IDLE, Ordering::Release);
        self.local.tokens_remaining.close();
        let round = self.local.overdraft_pool.begin_round();
        self.local.batch_id.store(batch_id, Ordering::Relaxed);
        self.local.active_workers.store(0, Ordering::Relaxed);
        self.local.reported_count.store(0, Ordering::Relaxed);
        if !self.local.tokens_remaining.open(batch_id, tokens) {
            // Permanent publication failures must return to supervisor cleanup,
            // which releases ownership before its bounded election retry.
            self.stopped.store(true, Ordering::Release);
            warn!(
                "normal-token batch cannot be published; recreate shared state after stopping all participants"
            );
            return Err(());
        }
        self.local.state.store(STATE_RUNNING, Ordering::Release);
        futex::wake_all(&self.local.state);
        if mode != BatchMode::Exclusive {
            self.global.queue[my_idx].store(self.generation, Ordering::Relaxed);
            self.pass_baton_locked(my_idx);
        }
        Ok(LocalBatch {
            id: batch_id,
            overdraft_round: round,
            mode,
            skip_sample,
        })
    }

    /// Once admitted, a batch belongs to its manager lease even after the next group starts.
    fn measure_local_batch(&self, plan: &SharePlan, running: &LocalBatch) -> (u64, u64) {
        let start = Instant::now();
        let batch = running.id;
        let mut last_progress = start;
        let mut last_observation = start;
        let mut timely_observations = true;
        let mut remaining = plan.tokens;
        let complete = loop {
            if !self.update_heartbeat() {
                return (0, 0);
            }
            let observed = Instant::now();
            timely_observations &=
                observed.duration_since(last_observation).as_micros() <= NO_PROGRESS_US as u128;
            last_observation = observed;
            let current = self.local.tokens_remaining.remaining();
            if current < remaining {
                last_progress = Instant::now();
            }
            remaining = current;
            if current == 0 {
                break true;
            }
            if self.sched_policy.is_fixed() {
                if start.elapsed().as_micros() >= plan.expected_run_us as u128 {
                    break false;
                }
            } else if last_progress.elapsed().as_micros() >= NO_PROGRESS_US as u128 {
                break false;
            }
            if start.elapsed().as_micros() >= plan.time_limit_us as u128 {
                break false;
            }
            thread::sleep(Duration::from_micros(200));
        };
        let (consumed, measurement_start_us) = {
            let Some(_guard) = self.transaction() else {
                return (0, 0);
            };
            if self.local.batch_id.load(Ordering::Acquire) != batch {
                return (0, 0);
            }
            let remaining = self.local.tokens_remaining.close();
            if running.mode != BatchMode::Exclusive && !complete {
                self.finish_local_batch_locked(running);
                return (0, 0);
            }
            // Capture before publishing MEASURING: a worker may enter as soon as
            // it observes that state, before this manager resumes polling.
            let measurement_start_us = monotonic_time_us();
            self.local.state.store(STATE_MEASURING, Ordering::Release);
            futex::wake_all(&self.local.state);
            (plan.tokens.saturating_sub(remaining), measurement_start_us)
        };
        // A worker may be inside CANN or idle between requests, unable to report.
        // Bound this wait; do not turn missing/late reports into a timing sample.
        let report_start = Instant::now();
        timely_observations &=
            report_start.duration_since(last_observation).as_micros() <= NO_PROGRESS_US as u128;
        let mut all_reported = false;
        while report_start.elapsed() < Duration::from_millis(LOCAL_REPORT_GRACE_MS) {
            if !self.update_heartbeat() {
                return (0, 0);
            }
            let active = self.local.active_workers.load(Ordering::Acquire);
            let reports = self
                .local
                .reports
                .iter()
                .filter(|r| {
                    r.occupied.load(Ordering::Acquire) != 0
                        && r.batch_id.load(Ordering::Acquire) == batch
                })
                .count();
            if reports >= active as usize {
                all_reported = true;
                break;
            }
            thread::sleep(Duration::from_micros(200));
        }
        let Some(_guard) = self.transaction() else {
            return (0, 0);
        };
        if self.local.batch_id.load(Ordering::Acquire) != batch {
            return (0, 0);
        }
        // Read the completed reports before publishing IDLE, which permits
        // retired contexts to release/reuse their report slots and entry stamps.
        // Only pre-entry delay is idle time; the bounded device drain is valid.
        let measured = if !running.skip_sample
            && !self.global.has_pending_launches()
            && timely_observations
            && complete
            && all_reported
            && self.measurements_started_promptly(batch, measurement_start_us)
            && !self.local.reports.iter().any(|report| {
                report.occupied.load(Ordering::Acquire) != 0
                    && report.batch_id.load(Ordering::Acquire) == batch
                    && report.duration_us.load(Ordering::Relaxed) == 0
            }) {
            self.aggregate_local_times(batch, consumed)
        } else {
            // Missing or untimed completions cannot train a partial average.
            (0, 0)
        };
        self.finish_local_batch_locked(running);
        if measured.0 > MAX_RUN_US + LOCAL_REPORT_GRACE_MS * 1000 {
            return (0, 0);
        }
        measured
    }

    fn finish_local_batch_locked(&self, running: &LocalBatch) {
        self.local.state.store(STATE_IDLE, Ordering::Release);
        if let Some(idx) = self.my_global_idx {
            if self.sched_policy == SchedPolicy::Dynamic {
                self.global
                    .set_pending_launches(idx, self.local.has_pending_launches());
            }
            if running.mode != BatchMode::Exclusive {
                self.global.queue[idx].store(0, Ordering::Relaxed);
            }
        }
        if self.sched_policy == SchedPolicy::Overdraft
            && let Some(round) = running.overdraft_round
        {
            self.local.overdraft_pool.open_idle(round);
        }
        futex::wake_all(&self.local.state);
    }

    fn measurements_started_promptly(&self, batch: u64, phase_start_us: u64) -> bool {
        phase_start_us != 0
            && self
                .local
                .reports
                .iter()
                .enumerate()
                .all(|(index, report)| {
                    if report.occupied.load(Ordering::Acquire) == 0
                        || report.batch_id.load(Ordering::Acquire) != batch
                    {
                        return true;
                    }
                    // Acquiring the completed batch also publishes its entry stamp.
                    let entry = self.local.measurement_started_us[index].load(Ordering::Relaxed);
                    entry != 0
                        && entry
                            .checked_sub(phase_start_us)
                            .is_some_and(|delay| delay <= NO_PROGRESS_US)
                })
    }

    fn honor_fixed_rest_wait(&mut self) -> bool {
        let Some(my_idx) = self.my_global_idx else {
            return false;
        };
        if let Some(deadline) = self.next_run_not_before.take() {
            while Instant::now() < deadline {
                if !self.update_heartbeat() {
                    return false;
                }
                thread::sleep(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(10)),
                );
            }
            let Some(_guard) = self.transaction() else {
                return false;
            };
            self.global.slots[my_idx]
                .is_active
                .store(1, Ordering::Release);
            self.global.signal_counter.fetch_add(1, Ordering::Release);
            futex::wake_all(&self.global.signal_counter);
        }
        true
    }

    fn aggregate_local_times(&self, batch_id: u64, tokens_for_stats: u64) -> (u64, u64) {
        let mut global_start = u64::MAX;
        let mut global_end = 0;
        let mut participants = 0;
        let mut admitted = 0u64;
        let mut report_clock = None;

        for i in 0..MAX_WORKERS {
            let slot = &self.local.reports[i];
            if slot.batch_id.load(Ordering::Acquire) == batch_id {
                let start = slot.cpu_start_us.load(Ordering::Relaxed);
                let dur = slot.duration_us.load(Ordering::Relaxed);

                if start == 0 {
                    return (0, 0);
                }
                if dur > 0 {
                    let clock = match start & REPORT_CLOCK_MASK {
                        REPORT_DEVICE_CLOCK => REPORT_DEVICE_CLOCK,
                        REPORT_ELAPSED_ONLY if start == REPORT_ELAPSED_ONLY => REPORT_ELAPSED_ONLY,
                        0 => 0,
                        _ => return (0, 0),
                    };
                    if report_clock.is_some_and(|previous| previous != clock)
                        || clock == REPORT_ELAPSED_ONLY && participants != 0
                    {
                        return (0, 0);
                    }
                    report_clock = Some(clock);
                    let start = start & !clock;
                    let Some(end) = start.checked_add(dur) else {
                        return (0, 0);
                    };

                    if start < global_start {
                        global_start = start;
                    }
                    if end > global_end {
                        global_end = end;
                    }
                    participants += 1;
                    admitted = admitted
                        .saturating_add(self.local.admitted_tokens[i].load(Ordering::Relaxed));
                }
            }
        }

        if participants == 0 {
            return (0, 0);
        }
        let total_duration = global_end.saturating_sub(global_start);
        // Completed reports publish only admissions that passed the post-check.
        // Debited but retired reservations must not dilute the timing average.
        if admitted == 0 || admitted > tokens_for_stats {
            return (0, 0);
        }
        let tokens_used = admitted;

        debug!(
            "[Manager-Aggregate] total participants: {}, earliest time: {}, latest time: {}",
            participants, global_start, global_end
        );
        debug!(
            "[Manager-Aggregate] total duration: {} us, consume Tokens: {}",
            total_duration, tokens_used
        );

        (total_duration, tokens_used)
    }

    fn update_local_stats(&mut self, duration_us: u64, tokens: u64) {
        let Some(my_idx) = self.my_global_idx else {
            return;
        };
        if tokens == 0
            || duration_us == 0
            || duration_us > MAX_RUN_US + LOCAL_REPORT_GRACE_MS * 1000
        {
            return;
        }
        let registry = self.registry.clone();
        let Ok(_guard) = registry.lock() else {
            return;
        };
        if !self.is_current() {
            return;
        }
        let new_avg = duration_us as f64 / tokens as f64;
        // Clamp swings but allow faster adaptation.
        let lower = (self.current_avg_us / 4).max(1);
        let upper = self.current_avg_us.saturating_mul(4).max(1);
        let alpha = self.ema_alpha;
        let estimate = |avg: f64| {
            self.current_avg_us as f64 * (1.0 - alpha)
                + avg.clamp(lower as f64, upper as f64) * alpha
        };
        self.current_avg_us = if self.dynamic_group().is_some() {
            estimate(new_avg).round() as u64
        } else {
            estimate(new_avg.floor()) as u64
        };

        self.global.slots[my_idx]
            .avg_kernel_time
            .store(self.current_avg_us, Ordering::Relaxed);
        self.global.slots[my_idx]
            .last_heartbeat
            .store(monotonic_time_us(), Ordering::Relaxed);
    }

    fn schedule_rest_wait(&mut self, rest_wait_us: u64) {
        if !self.sched_policy.is_fixed() || rest_wait_us == 0 {
            self.next_run_not_before = None;
            return;
        }
        let now = Instant::now();
        let deadline = now
            .checked_add(Duration::from_micros(rest_wait_us))
            .unwrap_or(now);
        self.next_run_not_before = Some(deadline);
    }

    fn update_heartbeat(&self) -> bool {
        let Some(_guard) = self.transaction() else {
            return false;
        };
        self.heartbeat_locked();
        true
    }

    // Only call while holding the registry transaction. A waiting manager must
    // stay locally alive without extending the current global owner's lifetime.
    fn heartbeat_locked(&self) {
        let now = monotonic_time_us();
        if let Some(my_idx) = self.my_global_idx {
            self.global.slots[my_idx]
                .last_heartbeat
                .store(now, Ordering::Release);
        }
        self.local.manager_heartbeat.store(now, Ordering::Release);
        if self.has_turn() {
            self.global.lock_timestamp.store(now, Ordering::Release);
        }
    }
}

impl Drop for ContainerManager {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let registry = self.registry.clone();
        let Ok(_guard) = registry.lock() else {
            return;
        };
        if self.is_current()
            && let Some(my_idx) = self.my_global_idx
        {
            self.global.slots[my_idx]
                .is_active
                .store(0, Ordering::Release);
            if self.has_turn() {
                self.global
                    .lock_owner
                    .store(MAX_MANAGERS as u32, Ordering::Release);
            }
        }
        if self.owns_local_lease() {
            self.local.initialized.swap(0, Ordering::AcqRel);
            self.local.overdraft_pool.close();
            self.local.manager_pid.store(0, Ordering::Release);
            self.local.manager_global_idx.store(-1, Ordering::Release);
            self.local.tokens_remaining.close();
            self.local.state.store(STATE_IDLE, Ordering::Release);
            futex::wake_all(&self.local.state);
        }
        if self.my_global_idx.is_some() {
            self.global.signal_counter.fetch_add(1, Ordering::Release);
            futex::wake_all(&self.global.signal_counter);
        }
    }
}
