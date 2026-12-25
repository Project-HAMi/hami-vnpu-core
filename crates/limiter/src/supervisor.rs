//! In-process manager supervisor.
//!
//! A process starts a lightweight supervisor on its first intercepted NPU use,
//! after leaving the dynamic loader. Supervisors in the same physical-card domain
//! race to become the *single* manager via a CAS on `LocalContainerShmem::manager_pid`.
//! The winner runs `ContainerManager::run()`; the losers stand by and watch, ready to
//! take over if the current manager dies. This guarantees one manager per Pod/card
//! while surviving crashes of whichever process happened to host it.

use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use log::{info, warn};

use crate::config::{MANAGER_POLL_MS, ManagerConfig};
use crate::manager::ContainerManager;
use crate::registry_lock::RegistryLock;
use crate::shmem::setup;
use crate::shmem::{
    GlobalRegistry, LocalContainerShmem, REGISTRY_PROTOCOL, STATE_IDLE, futex, heartbeat_is_fresh,
    monotonic_time_us,
};
use crate::worker::proc_alive;
use std::sync::Arc;

/// A manager is declared dead if its PID is gone OR its heartbeat is older than this.
/// Kept comfortably above the global watchdog (1s) so the two mechanisms don't fight,
/// and well above the sub-millisecond window between winning election and the first
/// heartbeat write.
const TAKEOVER_TIMEOUT_US: u64 = crate::config::MANAGER_HEARTBEAT_TIMEOUT_US;

/// A process must live at least this long before it may contend for the manager role.
/// `ld.so.preload` loads libvnpu into every process — including the short-lived helper
/// subprocesses CANN/torch spawn (TBE compilers etc.). Without this gate each one won the
/// election then exited, thrashing the manager (~45 takeovers/s). Real workers clear it easily.
const MANAGER_MIN_AGE_SECS: u64 = 3;
const _: () = assert!(MANAGER_MIN_AGE_SECS * 1_000_000 <= TAKEOVER_TIMEOUT_US);

/// Entry point for the supervisor thread. Never returns under normal operation
/// (loops forever electing/watching); returns early only when this process cannot or
/// should not host a manager, in which case the process runs worker-only.
pub fn run() {
    run_configured(None);
}

/// Supervise one physical card, independent of the calling process's logical IDs.
pub fn run_for_device(physical_device_id: u32) {
    run_configured(Some(physical_device_id));
}

fn run_configured(physical_device_id: Option<u32>) {
    let _ = env_logger::builder()
        .filter_level(log::LevelFilter::Info)
        .parse_default_env()
        .try_init();
    block_all_signals();

    let my_pid = std::process::id() as i32;

    let cfg = match ManagerConfig::from_env() {
        Ok(c) => {
            crate::config::require_distinct_shmem_paths(&c.global_shm_path, &c.local_shm_path);
            match physical_device_id {
                Some(device) => c.for_device(device),
                None => c,
            }
        }
        Err(e) => {
            warn!("[Supervisor] {e}; manager disabled, running worker-only.");
            return;
        }
    };

    thread::sleep(Duration::from_secs(MANAGER_MIN_AGE_SECS));
    if std::process::id() as i32 != my_pid {
        return;
    }

    crate::config::require_distinct_shmem_paths(&cfg.global_shm_path, &cfg.local_shm_path);
    let global = setup::open_global_registry(&cfg.global_shm_path);
    let registry = match RegistryLock::open(&cfg.global_shm_path) {
        Ok(lock) => Arc::new(lock),
        Err(error) => {
            warn!("[Supervisor] cannot open registry lock: {error}");
            return;
        }
    };
    {
        let Ok(_guard) = registry.lock() else {
            return;
        };
        let protocol = global.queue_head.load(Ordering::Acquire);
        if protocol != REGISTRY_PROTOCOL {
            // The layout remains compatible with device-plugin memory monitoring,
            // but old managers do not implement the fenced scheduling protocol.
            if protocol != 0
                || global
                    .slots
                    .iter()
                    .any(|s| s.is_active.load(Ordering::Acquire) != 0)
            {
                // Returning would eventually let the historical worker-startup
                // fallback run the application without quota enforcement.
                eprintln!(
                    "[Supervisor] incompatible scheduler registry: stop all sharing workloads and recreate the registry before upgrading"
                );
                unsafe {
                    libc::_exit(78);
                }
            }
            global.queue_tail.store(0, Ordering::Relaxed);
            global
                .queue_head
                .store(REGISTRY_PROTOCOL, Ordering::Release);
        }
    }
    let local = match setup::open_or_create_local(&cfg.local_shm_path) {
        Ok(local) => local,
        Err(error) => {
            eprintln!("[Supervisor] cannot open local shared memory: {error}");
            unsafe { libc::_exit(78) }
        }
    };
    {
        let Ok(_guard) = registry.lock() else {
            return;
        };
        if !bind_local_configuration(local, &cfg) {
            eprintln!(
                "[Supervisor] incompatible local state or resource configuration; stop all users and use a fresh local file"
            );
            unsafe { libc::_exit(78) }
        }
    }
    loop {
        if std::process::id() as i32 != my_pid {
            return;
        }
        let manager = {
            let Ok(_guard) = registry.lock() else {
                return;
            };
            let predecessor_generation = local.manager_generation.load(Ordering::Acquire);
            if let Some(old_pid) = try_become_manager(local, my_pid) {
                let predecessor =
                    reclaim_stale_global_slot(global, local, old_pid, predecessor_generation);
                // Former queue_tail is now a registry-wide lease sequence. Zero
                // remains reserved for uninitialized/legacy registrations.
                let Some(generation) = global.queue_tail.load(Ordering::Relaxed).checked_add(1)
                else {
                    eprintln!(
                        "[Supervisor] manager lease sequence exhausted; stop all users and recreate shared state"
                    );
                    unsafe { libc::_exit(78) }
                };
                global.queue_tail.store(generation, Ordering::Relaxed);
                local
                    .manager_generation
                    .store(generation, Ordering::Release);
                local.overdraft_pool.close();
                local.tokens_remaining.close();
                local.state.store(STATE_IDLE, Ordering::Release);
                futex::wake_all(&local.state);
                let manager = ContainerManager::new_with_predecessor(
                    global,
                    local,
                    my_pid,
                    cfg.clone(),
                    registry.clone(),
                    generation,
                    predecessor,
                );
                if manager.is_none() {
                    local.manager_pid.store(0, Ordering::Release);
                    local.manager_global_idx.store(-1, Ordering::Release);
                }
                manager
            } else {
                None
            }
        };
        if let Some(mut manager) = manager {
            info!("[Supervisor PID:{}] won manager election", my_pid);
            manager.run();
            // Drop fences cleanup against the current generation while holding
            // the same transaction as takeover; an old manager cannot reset it.
        }
        thread::sleep(Duration::from_millis(MANAGER_POLL_MS));
    }
}

/// Bind the file before election. The policy marker survives readiness
/// invalidation and is written last so an interrupted first bind can retry.
fn bind_local_configuration(local: &LocalContainerShmem, config: &ManagerConfig) -> bool {
    let policy = config.sched_policy.shared_id();
    let memory_bytes = config.memory_limit_mb * 1024 * 1024;
    let compute_limit = config.shared_compute_limit();
    let existing_policy = local.policy_id.load(Ordering::Acquire);
    if existing_policy != 0 {
        return existing_policy == policy
            && local.memory_limit.load(Ordering::Relaxed) == memory_bytes
            && local.compute_limit.load(Ordering::Relaxed) == compute_limit;
    }
    if local.initialized.load(Ordering::Relaxed) != 0
        || local.manager_generation.load(Ordering::Relaxed) != 0
        || local.manager_pid.load(Ordering::Relaxed) != 0
    {
        return false;
    }
    local.memory_limit.store(memory_bytes, Ordering::Relaxed);
    local.compute_limit.store(compute_limit, Ordering::Relaxed);
    local.policy_id.store(policy, Ordering::Release);
    true
}

/// Caller must hold the registry transaction throughout election and publication.
/// Attempt to claim the pod's single manager role. Returns `Some(predecessor_pid)` iff we
/// now own it — `0` for a fast-path win (no dead predecessor), or the dead manager's pid we
/// took over from (so the caller reclaims exactly that manager's global slot). `None` on loss.
fn try_become_manager(local: &LocalContainerShmem, my_pid: i32) -> Option<i32> {
    let owner = local.manager_pid.load(Ordering::Acquire);
    if owner != 0 && owner != my_pid && manager_alive(local, owner) {
        return None;
    }

    // The registry transaction serializes every election and lease cleanup.
    // Clear readiness before changing any lease/configuration fields. The
    // acquire half keeps subsequent writes behind this invalidation.
    local.initialized.swap(0, Ordering::AcqRel);
    if owner == my_pid
        || local
            .manager_pid
            .compare_exchange(owner, my_pid, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        local
            .manager_heartbeat
            .store(monotonic_time_us(), Ordering::Release);
        if owner != 0 && owner != my_pid {
            warn!(
                "[Supervisor PID:{}] took over from dead/stale manager {}",
                my_pid, owner
            );
        }
        return Some(if owner == my_pid { 0 } else { owner });
    }
    None
}

/// A manager is alive only if its PID is alive AND its heartbeat is fresh. The
/// heartbeat guards against PID recycling: a recycled PID can pass `proc_alive` while
/// the real manager is long gone.
fn manager_alive(local: &LocalContainerShmem, owner_pid: i32) -> bool {
    if !proc_alive(owner_pid) {
        return false;
    }
    let hb = local.manager_heartbeat.load(Ordering::Acquire);
    let now = monotonic_time_us();
    heartbeat_is_fresh(now, hb, TAKEOVER_TIMEOUT_US)
}

/// Only a matching predecessor may transfer its reserved slot to the new manager.
fn reclaim_stale_global_slot(
    global: &GlobalRegistry,
    local: &LocalContainerShmem,
    old_pid: i32,
    old_generation: u32,
) -> Option<usize> {
    if old_pid == 0 {
        return None;
    }
    let idx = local.manager_global_idx.load(Ordering::Acquire) as usize;
    let slot = global.slots.get(idx)?;
    if slot.pid.load(Ordering::Acquire) == old_pid
        && slot.generation.load(Ordering::Acquire) == old_generation
    {
        global.retire_manager(idx);
        return Some(idx);
    }
    None
}

/// Block every signal on the calling thread so signals are delivered to the AI app's
/// threads, not this background daemon thread.
fn block_all_signals() {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut set);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takeover_only_reserves_the_matching_predecessor() {
        let global: GlobalRegistry = unsafe { std::mem::zeroed() };
        let local: LocalContainerShmem = unsafe { std::mem::zeroed() };
        local.manager_global_idx.store(63, Ordering::Relaxed);
        let slot = &global.slots[63];
        slot.pid.store(42, Ordering::Relaxed);
        slot.generation.store(7, Ordering::Relaxed);
        slot.dynamic_generation.store(7, Ordering::Relaxed);
        slot.last_heartbeat
            .store(monotonic_time_us(), Ordering::Relaxed);
        slot.is_active.store(1, Ordering::Release);
        assert_eq!(reclaim_stale_global_slot(&global, &local, 42, 6), None);
        assert_eq!(reclaim_stale_global_slot(&global, &local, 41, 7), None);
        assert_eq!(slot.is_active.load(Ordering::Acquire), 1);
        assert!(!global.has_pending_launches());
        assert_eq!(reclaim_stale_global_slot(&global, &local, 42, 7), Some(63));
        assert_eq!(slot.is_active.load(Ordering::Acquire), 0);
        assert!(global.has_pending_launches());
    }

    #[test]
    fn election_invalidates_ready_state_before_new_configuration() {
        let local: LocalContainerShmem = unsafe { std::mem::zeroed() };
        let pid = std::process::id() as i32;
        local
            .initialized
            .store(REGISTRY_PROTOCOL, Ordering::Release);
        assert_eq!(try_become_manager(&local, pid), Some(0));
        assert_eq!(local.initialized.load(Ordering::Acquire), 0);
        assert_eq!(local.manager_pid.load(Ordering::Acquire), pid);
        // Re-election of this process must also wait for republication.
        local
            .initialized
            .store(REGISTRY_PROTOCOL, Ordering::Release);
        assert_eq!(try_become_manager(&local, pid), Some(0));
        assert_eq!(local.initialized.load(Ordering::Acquire), 0);
    }
    #[test]
    fn takeover_keeps_the_local_policy_and_quota_binding() {
        use crate::config::SchedPolicy;
        let local: LocalContainerShmem = unsafe { std::mem::zeroed() };
        let mut config = ManagerConfig {
            global_shm_path: String::new(),
            local_shm_path: String::new(),
            physical_device_id: Some(0),
            compute_limit: 25,
            spatial_groups: None,
            memory_limit_mb: 42,
            sched_policy: SchedPolicy::Fixed,
            overdraft: crate::config::OverdraftConfig {
                limit: 10,
                timeout_us: 5000,
                poll_interval_us: 1000,
            },
        };
        assert!(bind_local_configuration(&local, &config));
        let pid = std::process::id() as i32;
        local
            .initialized
            .store(REGISTRY_PROTOCOL, Ordering::Release);
        assert_eq!(try_become_manager(&local, pid), Some(0));
        assert!(bind_local_configuration(&local, &config));
        config.sched_policy = SchedPolicy::Dynamic;
        assert!(!bind_local_configuration(&local, &config));
        config.sched_policy = SchedPolicy::Fixed;
        config.memory_limit_mb = 0;
        assert!(!bind_local_configuration(&local, &config));
        assert_eq!(local.memory_limit.load(Ordering::Relaxed), 42 * 1024 * 1024);

        let legacy: LocalContainerShmem = unsafe { std::mem::zeroed() };
        legacy.manager_generation.store(42, Ordering::Relaxed);
        assert!(!bind_local_configuration(&legacy, &config));
    }
}
