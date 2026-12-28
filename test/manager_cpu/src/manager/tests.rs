use super::*;

impl ContainerManager {
    fn run_local_round(&self, plan: &SharePlan) -> (u64, u64) {
        let Ok(batch) = self.start_next_batch(plan.tokens) else {
            return (0, 0);
        };
        self.measure_local_batch(plan, &batch)
    }
}

#[test]
fn lease_cleanup_clears_only_its_own_ready_publication() {
    let m = manager(50.0, false, 500);
    let local = m.local;
    local.initialized.store(1, Ordering::Release);
    drop(m);
    assert_eq!(local.initialized.load(Ordering::Acquire), 0);

    let m = manager(50.0, false, 500);
    let local = m.local;
    local.initialized.store(1, Ordering::Release);
    local.manager_generation.store(2, Ordering::Release);
    drop(m);
    assert_eq!(local.initialized.load(Ordering::Acquire), 1);
}

fn manager(priority: f64, fixed: bool, average: u64) -> ContainerManager {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let local = Box::leak(Box::new(unsafe {
        std::mem::zeroed::<LocalContainerShmem>()
    }));
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "vnpu-manager-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::File::create(&path).unwrap();
    let registry = Arc::new(RegistryLock::open(path.to_str().unwrap()).unwrap());
    std::fs::remove_file(path).unwrap();
    let pid = std::process::id() as i32;
    local.manager_pid.store(pid, Ordering::Relaxed);
    local.manager_generation.store(1, Ordering::Relaxed);
    local
        .manager_heartbeat
        .store(monotonic_time_us(), Ordering::Relaxed);
    global.slots[0].pid.store(pid, Ordering::Relaxed);
    global.slots[0].generation.store(1, Ordering::Relaxed);
    global.slots[0]
        .compute_limit
        .store(priority as u64, Ordering::Relaxed);
    global.slots[0]
        .last_heartbeat
        .store(monotonic_time_us(), Ordering::Relaxed);
    global.slots[0].is_active.store(1, Ordering::Relaxed);
    global.slots[0]
        .avg_kernel_time
        .store(average, Ordering::Relaxed);
    ContainerManager {
        global,
        local,
        my_pid: std::process::id() as i32,
        my_global_idx: Some(0),
        physical_device_id: None,
        current_avg_us: average,
        compute_limit: priority,
        token_scale: 100.0,
        ema_alpha: 0.7,
        sched_policy: if fixed {
            SchedPolicy::Fixed
        } else {
            SchedPolicy::Dynamic
        },
        next_run_not_before: None,
        generation: 1,
        registry,
        stopped: Arc::new(AtomicBool::new(false)),
    }
}

#[test]
fn bounded_overdraft_round_opens_idle_and_next_round_closes_it() {
    let mut m = manager(10.0, false, 500);
    m.sched_policy = SchedPolicy::Overdraft;
    m.local.overdraft_limit.store(10, Ordering::Release);
    let plan = SharePlan {
        tokens: 1,
        time_limit_us: 10_000,
        expected_run_us: 500,
        rest_wait_us: 0,
        anchor_speed_us: 500,
    };
    // Even a round with no submitted work must release normal ownership and
    // open its IDLE allowance when the no-progress deadline expires.
    assert_eq!(m.run_local_round(&plan), (0, 0));
    let local = m.local;
    let acquire = || {
        local.overdraft_pool.try_acquire_idle(
            &local.state,
            &local.batch_id,
            STATE_IDLE,
            &local.overdraft_limit,
            true,
        )
    };
    assert!(acquire());
    assert!(m.start_local_batch(2, 1).is_ok());
    assert!(!acquire());
    // Publishing IDLE alone must not reopen the new round's gate.
    local.state.store(STATE_IDLE, Ordering::Release);
    assert!(!acquire());
    drop(m);
    assert!(!acquire());
}

#[test]
fn replaced_manager_cannot_close_successors_overdraft_allowance() {
    let m = manager(10.0, false, 500);
    let local = m.local;
    local.overdraft_limit.store(10, Ordering::Release);
    local.manager_generation.store(2, Ordering::Release);
    m.global.slots[0].generation.store(2, Ordering::Release);
    let round = local.overdraft_pool.begin_round().unwrap();
    assert!(local.overdraft_pool.open_idle(round));
    assert!(m.start_local_batch(8, 1).is_err());
    drop(m);
    assert!(local.overdraft_pool.try_acquire_idle(
        &local.state,
        &local.batch_id,
        STATE_IDLE,
        &local.overdraft_limit,
        true,
    ));
}

#[test]
fn ordinary_budgets_priorities_and_fixed_rest_are_unchanged() {
    for fixed in [false, true] {
        let a = manager(10.0, fixed, 500).calculate_fair_share();
        let b = manager(50.0, fixed, 500).calculate_fair_share();
        assert_eq!((a.tokens, b.tokens), (1000, 5000));
        assert_eq!((a.expected_run_us, b.expected_run_us), (500_000, 2_500_000));
        assert_eq!((a.time_limit_us, b.time_limit_us), (800_000, 3_800_000));
        assert_eq!(a.rest_wait_us, if fixed { 4_500_000 } else { 0 });
        assert_eq!(b.rest_wait_us, if fixed { 2_500_000 } else { 0 });
    }
}

#[test]
fn saturated_run_budget_is_bounded_instead_of_waiting_for_hours() {
    let m = manager(50.0, false, u64::MAX);
    let plan = m.calculate_fair_share();
    assert_eq!(plan.expected_run_us, MAX_RUN_US);
    assert_eq!(plan.time_limit_us, MAX_RUN_US);
}

fn report(m: &ContainerManager, index: usize, batch: u64, start: u64, duration: u64) {
    report_tokens(m, index, batch, start, duration, 1);
}

fn report_tokens(m: &ContainerManager, index: usize, batch: u64, start: u64, duration: u64, tokens: u64) {
    let slot = &m.local.reports[index];
    if m.local.measurement_started_us[index].load(Ordering::Acquire) == 0 {
        begin_measurement(m, index);
    }
    slot.cpu_start_us.store(start, Ordering::Relaxed);
    slot.duration_us.store(duration, Ordering::Relaxed);
    m.local.admitted_tokens[index].store(tokens, Ordering::Relaxed);
    slot.batch_id.store(batch, Ordering::Release);
}

fn begin_measurement(m: &ContainerManager, index: usize) {
    m.local.measurement_started_us[index]
        .store(crate::shmem::monotonic_time_us(), Ordering::Release);
}

fn measure_reported_batch(
    m: &ContainerManager,
    plan: &SharePlan,
    batch: &LocalBatch,
) -> (u64, u64) {
    m.local.active_workers.store(1, Ordering::Release);
    m.local.reports[0].occupied.store(1, Ordering::Release);
    m.local.tokens_remaining.close();
    thread::scope(|scope| {
        let run = scope.spawn(|| m.measure_local_batch(plan, batch));
        wait_until(|| m.local.state.load(Ordering::Acquire) == STATE_MEASURING);
        report_tokens(m, 0, batch.id, monotonic_time_us(), 2500, plan.tokens);
        run.join().unwrap()
    })
}

#[test]
fn report_aggregation_keeps_ordinary_interval_and_token_count() {
    let m = manager(50.0, false, 500);
    report(&m, 0, 7, 100, 200);
    report(&m, 1, 7, 200, 300);
    report(&m, 2, 6, 1, 1000);
    assert_eq!(m.aggregate_local_times(7, 13), (400, 2));
    assert_eq!(m.aggregate_local_times(8, 13), (0, 0));
}

#[test]
fn device_clock_reports_aggregate_without_legacy_host_timestamps() {
    let m = manager(50.0, false, 500);
    report(&m, 0, 7, REPORT_DEVICE_CLOCK | 4000, 2000);
    report(&m, 1, 7, REPORT_DEVICE_CLOCK | 5000, 3000);
    assert_eq!(m.aggregate_local_times(7, 13), (4000, 2));
    report(&m, 1, 7, 1000, 3000);
    assert_eq!(m.aggregate_local_times(7, 13), (0, 0));
}

#[test]
fn elapsed_only_reports_can_time_just_one_participant() {
    let m = manager(50.0, false, 500);
    report(&m, 0, 7, REPORT_ELAPSED_ONLY, 2500);
    assert_eq!(m.aggregate_local_times(7, 13), (2500, 1));
    report(&m, 1, 7, REPORT_ELAPSED_ONLY, 2200);
    assert_eq!(m.aggregate_local_times(7, 13), (0, 0));
}

#[test]
fn overflowing_report_end_cannot_train_the_average() {
    let m = manager(50.0, false, 500);
    report(&m, 0, 7, 10, u64::MAX);
    assert_eq!(m.aggregate_local_times(7, 13), (0, 0));
}

fn wait_until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !ready() {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
}

#[test]
fn polluted_estimates_bound_runtime_report_and_fixed_rest_budgets() {
    for fixed in [false, true] {
        let m = manager(20.0, fixed, 11_069_182);
        let plan = m.calculate_fair_share();
        assert!(plan.expected_run_us <= MAX_RUN_US);
        assert!(plan.time_limit_us <= MAX_RUN_US);
        assert!(plan.rest_wait_us <= MAX_RUN_US);
        assert_eq!(LOCAL_REPORT_GRACE_MS, 500);
    }
}

#[test]
fn capped_common_unit_keeps_relative_priorities() {
    let a = manager(20.0, false, 10_000);
    let b = manager(80.0, false, 10_000);
    a.global.slots[1].is_active.store(1, Ordering::Release);
    a.global.slots[1]
        .avg_kernel_time
        .store(10_000, Ordering::Release);
    a.global.slots[1].compute_limit.store(80, Ordering::Release);
    let a = a.calculate_fair_share();
    let b = b.calculate_fair_share();
    assert_eq!(a.tokens * 4, b.tokens);
    assert_eq!(a.expected_run_us * 4, b.expected_run_us);
}

#[test]
fn partially_consumed_batch_yields_after_progress_stops_without_using_idle_time_as_stats() {
    let m = manager(20.0, false, 11_069_182);
    let plan = SharePlan {
        tokens: 2000,
        time_limit_us: MAX_RUN_US,
        expected_run_us: MAX_RUN_US,
        rest_wait_us: 0,
        anchor_speed_us: 11_069_182,
    };
    let start = Instant::now();
    thread::scope(|scope| {
        let run = scope.spawn(|| m.run_local_round(&plan));
        wait_until(|| m.local.state.load(Ordering::Acquire) == STATE_RUNNING);
        m.local.active_workers.store(1, Ordering::Release);
        for _ in 0..116 {
            let snapshot = m.local.tokens_remaining.snapshot();
            assert!(m.local.tokens_remaining.try_acquire(snapshot, m.local.batch_id.load(Ordering::Acquire)));
        }
        assert_eq!(run.join().unwrap(), (0, 0));
    });
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "waited for the full runtime budget"
    );
    assert_eq!(m.local.state.load(Ordering::Acquire), STATE_IDLE);
    assert_eq!(m.local.tokens_remaining.remaining(), 0);
}

#[test]
fn completed_reported_batch_still_updates_execution_statistics() {
    let mut m = manager(20.0, false, 500);
    let plan = m.calculate_fair_share();
    let result = thread::scope(|scope| {
        let run = scope.spawn(|| m.run_local_round(&plan));
        wait_until(|| m.local.state.load(Ordering::Acquire) == STATE_RUNNING);
        let batch = m.local.batch_id.load(Ordering::Acquire);
        m.local.active_workers.store(1, Ordering::Release);
        m.local.reports[0].occupied.store(1, Ordering::Release);
        m.local.tokens_remaining.close();
        wait_until(|| m.local.state.load(Ordering::Acquire) == STATE_MEASURING);
        report_tokens(&m, 0, batch, monotonic_time_us(), 2500, plan.tokens);
        m.local.reported_count.store(1, Ordering::Release);
        run.join().unwrap()
    });
    assert_eq!(result, (2500, plan.tokens));
    m.update_local_stats(result.0, result.1);
    assert!(m.current_avg_us < 500);
}

#[test]
fn timely_measurement_with_slow_device_drain_updates_execution_statistics() {
    let mut m = manager(20.0, false, 500);
    let plan = SharePlan {
        tokens: 1,
        time_limit_us: MAX_RUN_US,
        expected_run_us: 500,
        rest_wait_us: 0,
        anchor_speed_us: 500,
    };
    let result = thread::scope(|scope| {
        let run = scope.spawn(|| m.run_local_round(&plan));
        wait_until(|| m.local.state.load(Ordering::Acquire) == STATE_RUNNING);
        let batch = m.local.batch_id.load(Ordering::Acquire);
        m.local.active_workers.store(1, Ordering::Release);
        m.local.reports[0].occupied.store(1, Ordering::Release);
        m.local.tokens_remaining.close();
        wait_until(|| m.local.state.load(Ordering::Acquire) == STATE_MEASURING);
        // Measurement begins promptly, but synchronization drains 40ms of device work.
        begin_measurement(&m, 0);
        thread::sleep(Duration::from_millis(40));
        report(&m, 0, batch, monotonic_time_us() - 40_000, 40_000);
        run.join().unwrap()
    });
    assert_eq!(result, (40_000, 1));
    m.update_local_stats(result.0, result.1);
    assert!(m.current_avg_us > 500, "valid device time must train the average");
}

#[test]
fn missing_and_stale_reports_do_not_count_as_completed_work() {
    let m = manager(20.0, false, 500);
    let plan = m.calculate_fair_share();
    thread::scope(|scope| {
        let run = scope.spawn(|| m.run_local_round(&plan));
        wait_until(|| m.local.state.load(Ordering::Acquire) == STATE_RUNNING);
        m.local.active_workers.store(1, Ordering::Release);
        m.local.reported_count.store(1, Ordering::Release); // late previous-batch writer
        m.local.reports[0].occupied.store(1, Ordering::Release);
        report(&m, 0, 0, monotonic_time_us(), 10_000_000_000);
        m.local.tokens_remaining.close();
        assert_eq!(run.join().unwrap(), (0, 0));
    });
    assert_eq!(m.current_avg_us, 500);
}

#[test]
fn waiting_over_takeover_timeout_keeps_local_lease_without_refreshing_other_owner() {
    let m = manager(20.0, false, 500);
    m.global.slots[1].is_active.store(1, Ordering::Release);
    m.global.lock_owner.store(1, Ordering::Release);
    m.global.lock_timestamp.store(monotonic_time_us(), Ordering::Release);
    thread::scope(|scope| {
        let run = scope.spawn(|| m.wait_for_global_turn());
        let start = Instant::now();
        let last = loop {
            let owner_stamp = monotonic_time_us();
            m.global.lock_timestamp.store(owner_stamp, Ordering::Release);
            if start.elapsed() >= Duration::from_millis(3150) {
                break owner_stamp;
            }
            thread::sleep(Duration::from_millis(30));
        };
        assert!(
            monotonic_time_us().saturating_sub(m.local.manager_heartbeat.load(Ordering::Acquire))
                < 500_000
        );
        assert_eq!(m.global.lock_timestamp.load(Ordering::Acquire), last);
        // Stop the other owner's heartbeat; the global watchdog still works.
        m.global.lock_timestamp.store(0, Ordering::Release);
        assert!(run.join().unwrap());
    });
    assert_eq!(m.global.lock_owner.load(Ordering::Acquire), 0);
    assert_eq!(m.global.slots[1].is_active.load(Ordering::Acquire), 0);
}

#[test]
fn replaced_manager_cannot_reset_successor_state_or_reused_slot_even_on_drop() {
    let mut m = manager(20.0, false, 500);
    let local = m.local;
    let global = m.global;
    assert!(m.start_local_batch(8, 123).is_ok());
    let old_ticket = local.tokens_remaining.snapshot();
    {
        let _guard = m.registry.lock().unwrap();
        local.manager_generation.store(2, Ordering::Release);
        global.slots[0].generation.store(2, Ordering::Release);
        local.state.store(STATE_RUNNING, Ordering::Release);
        local.batch_id.store(9, Ordering::Release);
        assert!(local.tokens_remaining.open(9, 123));
    }
    assert!(!m.update_heartbeat());
    assert!(m.start_local_batch(10, 999).is_err());
    assert!(!m.pass_baton());
    assert!(!m.wait_for_global_turn());
    m.update_local_stats(10_000, 100);
    drop(m);
    assert!(!local.tokens_remaining.try_acquire(old_ticket, 8));
    assert_eq!(local.state.load(Ordering::Acquire), STATE_RUNNING);
    assert_eq!(local.batch_id.load(Ordering::Acquire), 9);
    assert_eq!(local.tokens_remaining.remaining(), 123);
    assert_eq!(local.manager_generation.load(Ordering::Acquire), 2);
    assert_eq!(global.slots[0].is_active.load(Ordering::Acquire), 1);
}

#[test]
fn manager_round_closure_and_next_publication_invalidate_old_tickets() {
    let m = manager(20.0, false, 500);
    assert!(m.start_local_batch(41, 1).is_ok());
    let old = m.local.tokens_remaining.snapshot();
    let plan = SharePlan { tokens: 1, time_limit_us: 10_000,
        expected_run_us: 500, rest_wait_us: 0, anchor_speed_us: 500 };
    assert_eq!(m.run_local_round(&plan), (0, 0));
    assert_eq!(m.local.batch_id.load(Ordering::Acquire), 42);
    assert_eq!(m.local.state.load(Ordering::Acquire), STATE_IDLE);
    assert_eq!(m.local.tokens_remaining.remaining(), 0);
    assert!(!m.local.tokens_remaining.try_acquire(old, 41));
    assert!(m.start_local_batch(43, 1).is_ok());
    assert!(!m.local.tokens_remaining.try_acquire(old, 41));
    assert_eq!(m.local.tokens_remaining.remaining(), 1);
    let local = m.local;
    let latest = local.tokens_remaining.snapshot();
    drop(m);
    assert!(!local.tokens_remaining.try_acquire(latest, 43));
    assert_eq!(local.tokens_remaining.remaining(), 0);
    assert!(!local.tokens_remaining.open(43, 1));
}

#[test]
fn manager_does_not_wrap_an_exhausted_normal_batch_tag() {
    let mut m = manager(20.0, false, 500);
    assert!(m.start_local_batch(crate::shmem::NormalTokens::MAX_BATCH, 1).is_ok());
    let old = m.local.tokens_remaining.snapshot();
    let plan = SharePlan { tokens: 1, time_limit_us: 10_000,
        expected_run_us: 500, rest_wait_us: 0, anchor_speed_us: 500 };
    assert_eq!(m.run_local_round(&plan), (0, 0));
    assert_eq!(m.local.state.load(Ordering::Acquire), STATE_IDLE);
    assert_eq!(m.local.tokens_remaining.remaining(), 0);
    assert!(!m.local.tokens_remaining.try_acquire(old, crate::shmem::NormalTokens::MAX_BATCH));
    assert!(m.stopped.load(Ordering::Acquire));
    let batch = m.local.batch_id.load(Ordering::Acquire);
    m.run();
    assert_eq!(m.local.batch_id.load(Ordering::Acquire), batch);
    let global = m.global;
    let local = m.local;
    drop(m);
    assert_eq!(global.slots[0].is_active.load(Ordering::Acquire), 0);
    assert_eq!(global.lock_owner.load(Ordering::Acquire), MAX_MANAGERS as u32);
    assert_eq!(local.manager_pid.load(Ordering::Acquire), 0);
}

#[test]
fn rest_releases_global_turn_and_preserves_other_owners_heartbeat() {
    let mut m = manager(20.0, true, 500);
    m.global.slots[1].is_active.store(1, Ordering::Release);
    m.global.slots[1]
        .last_heartbeat
        .store(monotonic_time_us(), Ordering::Release);
    m.schedule_rest_wait(50_000);
    assert!(m.pass_baton());
    assert_eq!(m.global.lock_owner.load(Ordering::Acquire), 1);
    assert_eq!(m.global.slots[0].is_active.load(Ordering::Acquire), 2);
    let other_heartbeat = m.global.lock_timestamp.load(Ordering::Acquire);
    assert!(m.honor_fixed_rest_wait());
    assert_eq!(
        m.global.lock_timestamp.load(Ordering::Acquire),
        other_heartbeat
    );
    assert_eq!(m.global.slots[0].is_active.load(Ordering::Acquire), 1);
}

#[test]
fn handoff_ignores_duplicate_old_queue_entries_and_skips_dead_slots() {
    let m = manager(20.0, false, 500);
    for entry in &m.global.queue {
        entry.store(0, Ordering::Relaxed);
    }
    m.global.queue_head.store(u32::MAX, Ordering::Relaxed);
    m.global.queue_tail.store(u32::MAX, Ordering::Relaxed);
    m.global.slots[1].is_active.store(1, Ordering::Release);
    m.global.slots[1].last_heartbeat.store(0, Ordering::Release);
    m.global.slots[2].is_active.store(1, Ordering::Release);
    m.global.slots[2]
        .last_heartbeat
        .store(monotonic_time_us(), Ordering::Release);
    for _ in 0..128 {
        m.global.lock_owner.store(0, Ordering::Release);
        assert!(m.pass_baton());
        assert_eq!(m.global.lock_owner.load(Ordering::Acquire), 2);
    }
    assert_eq!(m.global.slots[1].is_active.load(Ordering::Acquire), 0);
    assert_eq!(m.global.queue_tail.load(Ordering::Acquire), u32::MAX);
}

#[test]
fn delayed_report_after_token_exhaustion_cannot_train_average() {
    let mut m = manager(20.0, false, 500);
    let plan = m.calculate_fair_share();
    let result = thread::scope(|scope| {
        let run = scope.spawn(|| m.run_local_round(&plan));
        wait_until(|| m.local.state.load(Ordering::Acquire) == STATE_RUNNING);
        let batch = m.local.batch_id.load(Ordering::Acquire);
        m.local.active_workers.store(1, Ordering::Release);
        m.local.reports[0].occupied.store(1, Ordering::Release);
        m.local.tokens_remaining.close();
        wait_until(|| m.local.state.load(Ordering::Acquire) == STATE_MEASURING);
        // The next request/hook arrives within the 500ms completion grace, but
        // its event interval includes an idle gap after the last admission.
        thread::sleep(Duration::from_millis(40));
        report(&m, 0, batch, monotonic_time_us() - 40_000, 40_000);
        m.local.reported_count.store(1, Ordering::Release);
        run.join().unwrap()
    });
    assert_eq!(result, (0, 0));
    m.update_local_stats(result.0, result.1);
    assert_eq!(m.current_avg_us, 500);
}

#[test]
fn mixed_timed_and_untimed_workers_do_not_train_a_partial_average() {
    let m = manager(20.0, false, 500);
    let plan = m.calculate_fair_share();
    thread::scope(|scope| {
        let run = scope.spawn(|| m.run_local_round(&plan));
        wait_until(|| m.local.state.load(Ordering::Acquire) == STATE_RUNNING);
        let batch = m.local.batch_id.load(Ordering::Acquire);
        m.local.active_workers.store(2, Ordering::Release);
        for slot in &m.local.reports[..2] {
            slot.occupied.store(1, Ordering::Release);
        }
        m.local.tokens_remaining.close();
        wait_until(|| m.local.state.load(Ordering::Acquire) == STATE_MEASURING);
        report(&m, 0, batch, monotonic_time_us(), 2500);
        report(&m, 1, batch, monotonic_time_us(), 0);
        assert_eq!(run.join().unwrap(), (0, 0));
    });
}

#[test]
fn manager_observation_gap_before_measuring_cannot_train_idle_time() {
    let m = manager(20.0, true, 500);
    let plan = SharePlan {
        tokens: 2000,
        expected_run_us: MAX_RUN_US,
        time_limit_us: MAX_RUN_US,
        rest_wait_us: 0,
        anchor_speed_us: 500,
    };
    thread::scope(|scope| {
        let run = scope.spawn(|| m.run_local_round(&plan));
        wait_until(|| m.local.state.load(Ordering::Acquire) == STATE_RUNNING);
        let batch = m.local.batch_id.load(Ordering::Acquire);
        {
            // Delay the next real manager observation, as if it was descheduled
            // after a worker consumed the final token but before MEASURING.
            let _guard = m.registry.lock().unwrap();
            m.local.active_workers.store(1, Ordering::Release);
            m.local.reports[0].occupied.store(1, Ordering::Release);
            m.local.tokens_remaining.close();
            thread::sleep(Duration::from_millis(40));
        }
        wait_until(|| m.local.state.load(Ordering::Acquire) == STATE_MEASURING);
        report(&m, 0, batch, monotonic_time_us() - 40_000, 40_000);
        assert_eq!(run.join().unwrap(), (0, 0));
    });
}

fn new_leased_manager(global: &'static GlobalRegistry, local: &'static LocalContainerShmem,
    pid: i32, config: ManagerConfig) -> Option<ContainerManager> {
    let path = std::env::temp_dir().join(format!("vnpu-lease-fixture-{}-{:p}", std::process::id(), local));
    std::fs::File::create(&path).unwrap();
    let registry = Arc::new(RegistryLock::open(path.to_str().unwrap()).unwrap());
    std::fs::remove_file(path).unwrap();
    local.manager_pid.store(pid, Ordering::Release);
    local.manager_generation.store(1, Ordering::Release);
    let guard = registry.lock().unwrap();
    let result = ContainerManager::new(global, local, pid, config, registry.clone(), 1);
    drop(guard);
    result
}

fn peer(global: &'static GlobalRegistry, policy: SchedPolicy, weight: u32) -> ContainerManager {
    let local = Box::leak(Box::new(unsafe {
        std::mem::zeroed::<LocalContainerShmem>()
    }));
    let config = ManagerConfig {
        global_shm_path: String::new(),
        local_shm_path: String::new(),
        compute_limit: weight,
        spatial_groups: None,
        memory_limit_mb: 4096,
        sched_policy: policy,
        physical_device_id: None,
        overdraft: crate::config::OverdraftConfig {
            limit: 10,
            timeout_us: 5000,
            poll_interval_us: 1000,
        },
    };
    new_leased_manager(global, local, 1000 + weight as i32, config).unwrap()
}

#[test]
fn dynamic_groups_open_one_weighted_batch_each_before_any_group_finishes() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let groups = [10, 30, 60].map(|weight| peer(global, SchedPolicy::Dynamic, weight));
    for (idx, m) in groups.iter().enumerate() {
        assert!(m.has_turn(), "group {idx} blocked by an unfinished peer");
        let tokens = m.calculate_fair_share().tokens;
        m.start_local_batch(1, tokens).unwrap();
        assert!(!m.has_turn());
        assert!(m.start_local_batch(2, tokens).is_err());
    }
    assert!(groups[0].has_turn());
    for (m, budget) in groups.iter().zip([556, 1667, 3334]) {
        assert_eq!(m.local.state.load(Ordering::Acquire), STATE_RUNNING);
        assert_eq!(m.local.tokens_remaining.remaining(), budget);
    }
}

#[test]
fn scaling_dynamic_weights_preserves_batch_sizes() {
    for weights in [[1, 1, 1], [33, 33, 33], [1, 3, 6], [10, 30, 60]] {
        let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
        let groups = weights.map(|weight| peer(global, SchedPolicy::Dynamic, weight));
        let expected = if weights[0] == weights[2] {
            [3334; 3]
        } else {
            [556, 1667, 3334]
        };
        assert_eq!(
            groups.each_ref().map(|m| m.calculate_fair_share().tokens),
            expected
        );
    }
}

#[test]
fn isolated_sample_waits_for_earlier_grants_to_close() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let a = peer(global, SchedPolicy::Dynamic, 10);
    let mut b = peer(global, SchedPolicy::Dynamic, 30);
    b.registry = a.registry.clone();
    let plan = a.calculate_fair_share();
    let batch = a.start_next_batch(plan.tokens).unwrap();
    assert!(b.has_turn());
    b.local.manager_heartbeat.store(0, Ordering::Release);
    thread::scope(|scope| {
        let next = scope.spawn(|| b.start_local_batch(CALIBRATION_INTERVAL, 100));
        wait_until(|| b.local.manager_heartbeat.load(Ordering::Acquire) != 0);
        assert_eq!(b.local.state.load(Ordering::Acquire), STATE_IDLE);
        a.local.tokens_remaining.close();
        a.measure_local_batch(&plan, &batch);
        let sample = next.join().unwrap().unwrap();
        assert!(sample.mode == BatchMode::Exclusive);
        assert!(b.has_turn());
    });
}

#[test]
fn orphaned_handoff_releases_the_turn_but_defers_calibration() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let [a, b, c] = [10, 30, 60].map(|weight| peer(global, SchedPolicy::Dynamic, weight));
    let first = a.start_next_batch(100).unwrap();
    a.local.procs[1].pending_launches.store(1, Ordering::Release);
    let pool = &a.local.tokens_remaining;
    assert!(pool.try_acquire(pool.snapshot(), first.id));
    let idx = a.my_global_idx.unwrap();
    assert!(b.has_turn());
    assert_eq!(global.queue[idx].load(Ordering::Acquire), a.generation);
    global.slots[idx].last_heartbeat.store(
        monotonic_time_us() - GLOBAL_WATCHDOG_TIMEOUT_US - 1,
        Ordering::Release,
    );

    let plan = b.calculate_fair_share();
    let start = Instant::now();
    let sample = b
        .start_local_batch(CALIBRATION_INTERVAL, plan.tokens)
        .unwrap();
    assert!(start.elapsed() < Duration::from_micros(GLOBAL_WATCHDOG_TIMEOUT_US));
    assert!(sample.mode == BatchMode::WeightedOverlap);
    assert!(sample.skip_sample);
    assert_eq!(global.slots[idx].is_active.load(Ordering::Acquire), 0);
    assert_eq!(global.queue[idx].load(Ordering::Acquire), 0);
    assert!(!a.update_heartbeat());
    b.local.tokens_remaining.close();
    b.measure_local_batch(&plan, &sample);
    assert!(c.has_turn());
    let next = c.start_local_batch(CALIBRATION_INTERVAL, 10).unwrap();
    assert!(next.mode == BatchMode::WeightedOverlap && next.skip_sample);
    assert!(b.has_turn());
}

#[test]
fn published_pending_call_survives_owner_timeout_and_expires_without_takeover() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let [a, b, c] = [10, 30, 60].map(|weight| peer(global, SchedPolicy::Dynamic, weight));
    let idx = a.my_global_idx.unwrap();
    a.local.procs[1].pending_launches.store(1, Ordering::Release);
    global.set_pending_launches(idx, true);
    let stale = monotonic_time_us() - GLOBAL_WATCHDOG_TIMEOUT_US - 1;
    global.slots[idx].last_heartbeat.store(stale, Ordering::Release);
    global.lock_timestamp.store(stale, Ordering::Release);
    assert!(b.wait_for_global_turn());
    assert_eq!(global.slots[idx].is_active.load(Ordering::Acquire), 0);
    let plan = b.calculate_fair_share();
    let batch = b.start_local_batch(CALIBRATION_INTERVAL, plan.tokens).unwrap();
    assert!(batch.mode == BatchMode::WeightedOverlap && batch.skip_sample);
    b.local.tokens_remaining.close();
    b.measure_local_batch(&plan, &batch);
    assert!(c.has_turn());
    global.slots[idx].last_heartbeat.store(
        monotonic_time_us() - crate::config::CALIBRATION_RECOVERY_US - 1,
        Ordering::Release,
    );
    let batch = c.start_local_batch(CALIBRATION_INTERVAL, 10).unwrap();
    assert!(batch.mode == BatchMode::Exclusive && !batch.skip_sample);
}

#[test]
fn unrelated_registration_cannot_clear_a_recovering_groups_marker() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let a = peer(global, SchedPolicy::Dynamic, 60);
    let idx = a.my_global_idx.unwrap();
    a.start_next_batch(100).unwrap();
    global.slots[idx].last_heartbeat.store(
        monotonic_time_us() - GLOBAL_WATCHDOG_TIMEOUT_US - 1,
        Ordering::Release,
    );
    global.retire_manager(idx);
    let other = peer(global, SchedPolicy::Dynamic, 30);
    assert_ne!(other.my_global_idx, Some(idx));
    assert!(global.has_pending_launches());
    global.slots[idx].last_heartbeat.store(
        monotonic_time_us() - crate::config::CALIBRATION_RECOVERY_US - 1,
        Ordering::Release,
    );
    let later = peer(global, SchedPolicy::Dynamic, 10);
    assert_eq!(later.my_global_idx, Some(idx));
    assert!(!global.has_pending_launches());
    assert!(later.is_current());
}

#[test]
fn handoff_skips_an_orphan_but_preserves_a_reused_slot() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let [a, b, c] = [10, 30, 60].map(|weight| peer(global, SchedPolicy::Dynamic, weight));
    a.start_next_batch(100).unwrap();
    b.start_next_batch(100).unwrap();
    let first = a.my_global_idx.unwrap();
    let reused = b.my_global_idx.unwrap();
    let successor = b.generation + 1;
    global.slots[reused]
        .generation
        .store(successor, Ordering::Release);
    global.slots[reused]
        .dynamic_generation
        .store(successor, Ordering::Release);
    let stale = monotonic_time_us() - GLOBAL_WATCHDOG_TIMEOUT_US - 1;
    for idx in [first, reused] {
        global.slots[idx]
            .last_heartbeat
            .store(stale, Ordering::Release);
    }

    c.start_next_batch(100).unwrap();
    assert_eq!(global.lock_owner.load(Ordering::Acquire), reused as u32);
    assert_eq!(global.slots[first].is_active.load(Ordering::Acquire), 0);
    assert_eq!(global.queue[first].load(Ordering::Acquire), 0);
    assert_eq!(global.slots[reused].is_active.load(Ordering::Acquire), 1);
}

#[test]
fn returning_the_turn_does_not_restart_the_orphan_watchdog() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let a = peer(global, SchedPolicy::Dynamic, 10);
    let b = peer(global, SchedPolicy::Dynamic, 30);
    a.start_next_batch(100).unwrap();
    let plan = b.calculate_fair_share();
    let batch = b.start_next_batch(plan.tokens).unwrap();
    b.local.tokens_remaining.close();
    b.measure_local_batch(&plan, &batch);
    assert!(a.has_turn());
    let idx = a.my_global_idx.unwrap();
    global.slots[idx].last_heartbeat.store(
        monotonic_time_us() - GLOBAL_WATCHDOG_TIMEOUT_US - 1,
        Ordering::Release,
    );

    let start = Instant::now();
    assert!(b.wait_for_global_turn());
    assert!(start.elapsed() < Duration::from_micros(GLOBAL_WATCHDOG_TIMEOUT_US / 2));
    assert_eq!(global.queue[idx].load(Ordering::Acquire), 0);
    assert!(!a.update_heartbeat());
}

#[test]
fn pending_launch_defers_calibration_across_partial_batches() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let a = peer(global, SchedPolicy::Dynamic, 10);
    let b = peer(global, SchedPolicy::Dynamic, 30);
    let pending = &a.local.procs[0].pending_launches;
    let pool = &a.local.tokens_remaining;
    let plan = a.calculate_fair_share();
    let first = a.start_next_batch(plan.tokens).unwrap();
    pending.store(1, Ordering::Release);
    assert!(pool.try_acquire(pool.snapshot(), first.id));
    assert_eq!(a.measure_local_batch(&plan, &first), (0, 0));
    for round in 1..=2 {
        let other = b.calculate_fair_share();
        let batch = b
            .start_local_batch(CALIBRATION_INTERVAL * round, other.tokens)
            .unwrap();
        assert!(batch.mode == BatchMode::WeightedOverlap);
        assert!(batch.skip_sample);
        assert!(a.has_turn());
        assert_eq!(measure_reported_batch(&b, &other, &batch), (0, 0));
        if round == 2 {
            pending.store(0, Ordering::Release);
        }
        assert_eq!(a.run_local_round(&plan), (0, 0));
    }
    let sample = b.start_local_batch(3 * CALIBRATION_INTERVAL, 100).unwrap();
    assert!(sample.mode == BatchMode::Exclusive);
    assert!(!sample.skip_sample);
    assert!(b.has_turn());
}

#[test]
fn pending_launch_published_mid_batch_discards_timing() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let [a, b] = [50, 50].map(|weight| peer(global, SchedPolicy::Dynamic, weight));
    let plan = a.calculate_fair_share();
    let first = a.start_next_batch(plan.tokens).unwrap();
    let pool = &a.local.tokens_remaining;
    a.local.procs[0]
        .pending_launches
        .store(1, Ordering::Release);
    assert!(pool.try_acquire(pool.snapshot(), first.id));

    let other = b.calculate_fair_share();
    let batch = b.start_next_batch(other.tokens).unwrap();
    assert!(!batch.skip_sample);
    assert_eq!(a.measure_local_batch(&plan, &first), (0, 0));
    assert!(global.has_pending_launches());
    assert_eq!(measure_reported_batch(&b, &other, &batch), (0, 0));
}

#[test]
fn peer_retired_during_handoff_discards_timing() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let [a, b] = [50, 50].map(|weight| peer(global, SchedPolicy::Dynamic, weight));
    a.start_next_batch(100).unwrap();
    let slot = &global.slots[a.my_global_idx.unwrap()];
    slot.last_heartbeat.store(
        monotonic_time_us() - GLOBAL_WATCHDOG_TIMEOUT_US - 1,
        Ordering::Release,
    );
    assert!(!global.has_pending_launches());

    let plan = b.calculate_fair_share();
    let batch = b.start_next_batch(plan.tokens).unwrap();
    assert_eq!(slot.is_active.load(Ordering::Acquire), 0);
    assert!(global.has_pending_launches());
    assert_eq!(measure_reported_batch(&b, &plan, &batch), (0, 0));
}

#[test]
fn report_timeout_defers_a_waiting_calibration() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let a = peer(global, SchedPolicy::Dynamic, 10);
    let mut b = peer(global, SchedPolicy::Dynamic, 30);
    b.registry = a.registry.clone();
    let plan = a.calculate_fair_share();
    let first = a.start_next_batch(plan.tokens).unwrap();
    a.local.procs[1].pending_launches.store(1, Ordering::Release);
    a.local.active_workers.store(1, Ordering::Release);
    a.local.tokens_remaining.close();
    b.local.manager_heartbeat.store(0, Ordering::Release);
    thread::scope(|scope| {
        let next = scope.spawn(|| b.start_local_batch(CALIBRATION_INTERVAL, 100));
        wait_until(|| b.local.manager_heartbeat.load(Ordering::Acquire) != 0);
        assert_eq!(a.measure_local_batch(&plan, &first), (0, 0));
        let batch = next.join().unwrap().unwrap();
        assert!(batch.mode == BatchMode::WeightedOverlap);
        assert!(batch.skip_sample);
        assert!(a.has_turn());
    });
}

#[test]
fn pending_markers_ignore_expired_slots_and_reset_on_reuse() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    for idx in [0, 31, 32, 63] {
        global.slots[idx].generation.store(1, Ordering::Relaxed);
        global.slots[idx]
            .dynamic_generation
            .store(1, Ordering::Relaxed);
        global.slots[idx].is_active.store(1, Ordering::Release);
        global.set_pending_launches(idx, true);
    }
    for idx in [0, 31, 32, 63] {
        assert!(global.has_pending_launches());
        global.slots[idx].is_active.store(0, Ordering::Release);
    }
    assert!(!global.has_pending_launches());
    let a = peer(global, SchedPolicy::Dynamic, 10);
    assert_eq!(a.my_global_idx, Some(0));
    assert!(!global.has_pending_launches());
    global.slots[63].generation.store(2, Ordering::Relaxed);
    global.slots[63].is_active.store(1, Ordering::Release);
    assert!(!global.has_pending_launches());
}

#[test]
fn partial_overlap_closes_without_requesting_a_discarded_measurement() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let a = peer(global, SchedPolicy::Dynamic, 33);
    let b = peer(global, SchedPolicy::Dynamic, 33);
    let plan = a.calculate_fair_share();
    let batch = a.start_next_batch(plan.tokens).unwrap();
    let pool = &a.local.tokens_remaining;
    assert!(pool.try_acquire(pool.snapshot(), batch.id));
    a.local.active_workers.store(1, Ordering::Release);
    let start = Instant::now();
    assert_eq!(a.measure_local_batch(&plan, &batch), (0, 0));
    assert!(start.elapsed() < Duration::from_millis(LOCAL_REPORT_GRACE_MS / 2));
    assert_eq!(a.local.state.load(Ordering::Acquire), STATE_IDLE);
    assert_eq!(pool.remaining(), 0);
    assert!(b.has_turn());
    let _guard = b.transaction().unwrap();
    assert!(!b.overlapping_peer_locked(b.my_global_idx.unwrap()));
}

#[test]
fn dynamic_batch_finishes_and_updates_timing_after_handoff() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let mut a = peer(global, SchedPolicy::Dynamic, 10);
    let b = peer(global, SchedPolicy::Dynamic, 30);
    let plan = a.calculate_fair_share();
    let batch = a.start_next_batch(plan.tokens).unwrap();
    assert!(b.has_turn());
    let heartbeat = global.lock_timestamp.load(Ordering::Acquire);
    let sample = measure_reported_batch(&a, &plan, &batch);
    assert_eq!(sample, (2500, plan.tokens));
    a.update_local_stats(sample.0, sample.1);
    assert!(a.current_avg_us < DEFAULT_AVG_US);
    assert_eq!(a.local.state.load(Ordering::Acquire), STATE_IDLE);
    assert_eq!(global.lock_timestamp.load(Ordering::Acquire), heartbeat);
    assert!(b.has_turn());
}

#[test]
fn stale_dynamic_marker_does_not_enable_overlap_on_slot_reuse() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let a = peer(global, SchedPolicy::Dynamic, 10);
    let b = peer(global, SchedPolicy::Dynamic, 30);
    let idx = b.my_global_idx.unwrap();
    global.slots[idx].generation.fetch_add(1, Ordering::Release);
    a.start_local_batch(1, 10).unwrap();
    assert!(a.has_turn());
}

#[test]
fn late_completion_cannot_clear_a_replacement_grant() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let a = peer(global, SchedPolicy::Dynamic, 33);
    let b = peer(global, SchedPolicy::Dynamic, 33);
    let plan = a.calculate_fair_share();
    let batch = a.start_next_batch(plan.tokens).unwrap();
    assert!(b.has_turn());
    let local = a.local;
    let idx = a.my_global_idx.unwrap();
    let successor = a.generation + 1;
    local.manager_generation.store(successor, Ordering::Release);
    global.slots[idx]
        .generation
        .store(successor, Ordering::Release);
    global.slots[idx]
        .dynamic_generation
        .store(successor, Ordering::Release);
    global.queue[idx].store(successor, Ordering::Release);
    local.batch_id.store(batch.id + 1, Ordering::Release);
    assert!(local.tokens_remaining.open(batch.id + 1, 42));
    assert_eq!(a.measure_local_batch(&plan, &batch), (0, 0));
    drop(a);
    assert_eq!(local.tokens_remaining.remaining(), 42);
    assert_eq!(global.queue[idx].load(Ordering::Acquire), successor);
    assert!(b.has_turn());
}

#[test]
fn mixed_policies_keep_exclusive_turns() {
    for policy in [SchedPolicy::Fixed, SchedPolicy::Overdraft] {
        let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
        let a = peer(global, SchedPolicy::Dynamic, 20);
        let b = peer(global, SchedPolicy::Dynamic, 30);
        let other = peer(global, policy, 50);
        if policy == SchedPolicy::Fixed {
            global.slots[other.my_global_idx.unwrap()]
                .is_active
                .store(2, Ordering::Release);
        }
        a.start_local_batch(1, 10).unwrap();
        assert!(a.has_turn());
        assert!(b.start_local_batch(1, 10).is_err());
    }
}

fn global_snapshot(global: &GlobalRegistry) -> Vec<u64> {
    let mut values = vec![global.lock_owner.load(Ordering::Acquire) as u64,
        global.lock_timestamp.load(Ordering::Acquire),
        global.queue_head.load(Ordering::Acquire) as u64,
        global.queue_tail.load(Ordering::Acquire) as u64,
        global.signal_counter.load(Ordering::Acquire) as u64];
    values.extend(global.queue.iter().map(|value| value.load(Ordering::Acquire) as u64));
    for slot in &global.slots {
        values.extend([slot.pid.load(Ordering::Acquire) as u64,
            slot.avg_kernel_time.load(Ordering::Acquire), slot.last_heartbeat.load(Ordering::Acquire),
            slot.is_active.load(Ordering::Acquire) as u64, slot.compute_limit.load(Ordering::Acquire)]);
    }
    values
}

#[test]
fn spatial_memory_manager_does_not_register_or_change_another_pods_compute_turn() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let local = Box::leak(Box::new(unsafe { std::mem::zeroed::<LocalContainerShmem>() }));
    // Even a full compute registry must not prevent spatial memory management.
    for (index, slot) in global.slots.iter().enumerate() {
        slot.is_active.store(1, Ordering::Relaxed);
        slot.pid.store(index as i32 + 100, Ordering::Relaxed);
        slot.avg_kernel_time.store(1000 + index as u64, Ordering::Relaxed);
    }
    global.lock_owner.store(5, Ordering::Relaxed);
    global.lock_timestamp.store(123, Ordering::Relaxed);
    global.queue_head.store(7, Ordering::Relaxed);
    global.queue_tail.store(12, Ordering::Relaxed);
    global.signal_counter.store(14, Ordering::Relaxed);
    let before = global_snapshot(global);
    // Election invalidates readiness; this must not erase the live ledger metric.
    local.initialized.store(0, Ordering::Relaxed);
    local.memory_used.store(4096, Ordering::Relaxed);
    local.manager_pid.store(std::process::id() as i32, Ordering::Relaxed);
    let round = local.overdraft_pool.begin_round().unwrap();
    assert!(local.overdraft_pool.open_idle(round));
    let config = ManagerConfig { global_shm_path: String::new(), local_shm_path: String::new(),
        compute_limit: 33, spatial_groups: None, memory_limit_mb: 20480, sched_policy: SchedPolicy::Spatial,
        physical_device_id: None,
        overdraft: crate::config::OverdraftConfig { limit: 10, timeout_us: 5000, poll_interval_us: 1000 } };
    let mut m = new_leased_manager(global, local, std::process::id() as i32, config).unwrap();
    assert_eq!(m.my_global_idx, None);
    assert_eq!(local.manager_global_idx.load(Ordering::Acquire), -1);
    assert_eq!(local.memory_limit.load(Ordering::Acquire), 20480 * MB_TO_BYTES);
    assert_eq!(local.memory_used.load(Ordering::Acquire), 4096);
    assert_eq!(local.initialized.load(Ordering::Acquire), 1);
    assert_eq!(local.overdraft_limit.load(Ordering::Acquire), 0);
    assert!(!local.overdraft_pool.try_acquire(local.overdraft_pool.snapshot(), 10, true));
    m.wait_for_global_turn();
    m.pass_baton();
    m.update_local_stats(1000, 1);
    m.update_heartbeat();
    assert!(local.manager_heartbeat.load(Ordering::Acquire) > 0);
    assert_eq!(global_snapshot(global), before);
    drop(m);
    assert_eq!(global_snapshot(global), before, "memory-only Drop must not signal or clear compute slots");
}

#[test]
fn spatial_and_dynamic_can_share_a_registry_without_spatial_joining_rotation() {
    let global = Box::leak(Box::new(unsafe { std::mem::zeroed::<GlobalRegistry>() }));
    let dynamic_local = Box::leak(Box::new(unsafe { std::mem::zeroed::<LocalContainerShmem>() }));
    let spatial_local = Box::leak(Box::new(unsafe { std::mem::zeroed::<LocalContainerShmem>() }));
    let config = ManagerConfig { global_shm_path: String::new(), local_shm_path: String::new(),
        compute_limit: 33, spatial_groups: None, memory_limit_mb: 20480, sched_policy: SchedPolicy::Dynamic,
        physical_device_id: None,
        overdraft: crate::config::OverdraftConfig { limit: 10, timeout_us: 5000, poll_interval_us: 1000 } };
    let dynamic = new_leased_manager(global, dynamic_local, 1001, config.clone()).unwrap();
    let spatial = new_leased_manager(global, spatial_local, 1002,
        ManagerConfig { sched_policy: SchedPolicy::Spatial, ..config }).unwrap();
    assert_eq!(dynamic.my_global_idx, Some(0));
    assert_eq!(spatial.my_global_idx, None);
    assert_eq!(global.slots.iter().filter(|slot| slot.is_active.load(Ordering::Acquire) == 1).count(), 1);
    spatial.wait_for_global_turn();
    spatial.pass_baton();
    assert_eq!(global.queue_tail.load(Ordering::Acquire), 0);
    dynamic.wait_for_global_turn();
    dynamic.pass_baton();
    assert_eq!(global.lock_owner.load(Ordering::Acquire), 0);
    assert_eq!(global.queue_tail.load(Ordering::Acquire), 0);
    let before = global_snapshot(global);
    spatial.update_heartbeat();
    drop(spatial);
    assert_eq!(global_snapshot(global), before);
    assert_eq!(global.slots[0].pid.load(Ordering::Acquire), 1001);
    assert_eq!(global.slots[0].is_active.load(Ordering::Acquire), 1);
}

#[test]
fn physical_card_domains_keep_registry_quota_and_allowance_independent() {
    let directory = std::env::temp_dir().join(format!(
        "vnpu-card-domains-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    let base = ManagerConfig {
        global_shm_path: directory.join("global").to_str().unwrap().to_owned(),
        local_shm_path: directory.join("local").to_str().unwrap().to_owned(),
        physical_device_id: None,
        compute_limit: 30,
        spatial_groups: None,
        memory_limit_mb: 1024,
        sched_policy: SchedPolicy::Overdraft,
        overdraft: crate::config::OverdraftConfig {
            limit: 10, timeout_us: 5000, poll_interval_us: 1000,
        },
    };
    let a = base.for_device(7);
    let b = base.for_device(3);
    let global_a = crate::shmem::setup::open_global_registry(&a.global_shm_path);
    let global_b = crate::shmem::setup::open_global_registry(&b.global_shm_path);
    let local_a = crate::shmem::setup::open_or_create_local(&a.local_shm_path).unwrap();
    let local_b = crate::shmem::setup::open_or_create_local(&b.local_shm_path).unwrap();
    let pid = std::process::id() as i32;
    let manager_a = new_leased_manager(global_a, local_a, pid, a.clone()).unwrap();
    let manager_b = new_leased_manager(global_b, local_b, pid, b).unwrap();
    assert_eq!(manager_a.my_global_idx, Some(0));
    assert_eq!(manager_b.my_global_idx, Some(0));
    assert_eq!(manager_a.physical_device_id, Some(7));
    assert_eq!(manager_b.physical_device_id, Some(3));
    assert_eq!(local_a.memory_limit.load(Ordering::Acquire), 1024 * MB_TO_BYTES);
    assert_eq!(local_b.memory_limit.load(Ordering::Acquire), 1024 * MB_TO_BYTES);

    let other_registry_before = global_snapshot(global_b);
    local_a.memory_used.store(1024 * MB_TO_BYTES, Ordering::Release);
    assert!(local_a.tokens_remaining.open(1, 17));
    local_a.state.store(STATE_RUNNING, Ordering::Release);
    local_a.procs[0].pid.store(pid, Ordering::Release);
    local_a.procs[0].hbm_used[0].store(1024 * MB_TO_BYTES, Ordering::Release);
    let round = local_a.overdraft_pool.begin_round().unwrap();
    assert!(local_a.overdraft_pool.open_idle(round));
    manager_a.wait_for_global_turn();
    manager_a.pass_baton();
    assert_eq!(global_snapshot(global_b), other_registry_before);
    assert_eq!(local_b.memory_used.load(Ordering::Acquire), 0);
    assert_eq!(local_b.tokens_remaining.remaining(), 0);
    assert_eq!(local_b.state.load(Ordering::Acquire), STATE_IDLE);
    assert!(!local_b.overdraft_pool.try_acquire(local_b.overdraft_pool.snapshot(), 10, true));

    // A later client mapping the same card observes its live ledger; another card
    // cannot reset it merely because both manager threads have the same PID.
    let reopened = crate::shmem::setup::open_or_create_local(&a.local_shm_path).unwrap();
    assert_eq!(reopened.memory_used.load(Ordering::Acquire), 1024 * MB_TO_BYTES);
    assert_eq!(reopened.procs[0].hbm_used[0].load(Ordering::Acquire), 1024 * MB_TO_BYTES);
    assert_eq!(reopened.tokens_remaining.remaining(), 17);
    drop(manager_a);
    assert_eq!(global_snapshot(global_b), other_registry_before);
    assert_eq!(global_b.slots[0].is_active.load(Ordering::Acquire), 1);
    drop(manager_b);
    std::fs::remove_dir_all(directory).unwrap();
}


#[test]
fn isolated_dcmi_snapshot_cannot_overwrite_owned_or_pending_reservations() {
    let local = unsafe { std::mem::zeroed::<LocalContainerShmem>() };
    local.procs[0].pid.store(1234, Ordering::Release);
    local.procs[0].hbm_used[0].store(80, Ordering::Release);
    local.procs[0].hbm_used[1].store(12, Ordering::Release);
    local.memory_used.store(137, Ordering::Release);
    let rows = [
        crate::dcmi_protocol::Record { device: 0, pid: 1234, bytes: 999 },
        crate::dcmi_protocol::Record { device: 0, pid: 4321, bytes: 500 },
    ];
    assert_eq!(observe_snapshot(&local, Some(7), &rows), 1);
    assert_eq!(local.memory_used.load(Ordering::Acquire), 137);
    assert_eq!(local.procs[0].hbm_used[0].load(Ordering::Acquire), 80);
    assert_eq!(local.procs[0].hbm_used[1].load(Ordering::Acquire), 12);
}

#[test]
fn replaced_spatial_manager_cannot_refresh_or_clear_successors_state() {
    let mut m = manager(30.0, false, 500);
    m.my_global_idx = None;
    m.sched_policy = SchedPolicy::Spatial;
    let local = m.local;
    local.manager_global_idx.store(-1, Ordering::Release);
    assert!(m.update_heartbeat());
    local.manager_generation.store(2, Ordering::Release);
    local.manager_heartbeat.store(123, Ordering::Release);
    assert!(!m.update_heartbeat());
    drop(m);
    assert_eq!(local.manager_pid.load(Ordering::Acquire), std::process::id() as i32);
    assert_eq!(local.manager_heartbeat.load(Ordering::Acquire), 123);
}

#[test]
fn measurement_entry_validation_rejects_missing_stale_and_late_timestamps() {
    let m = manager(20.0, false, 500);
    m.local.reports[0].occupied.store(1, Ordering::Release);
    report(&m, 0, 42, 1, 40_000);
    for (entry, accepted) in [(0, false), (999, false), (1000, true),
                              (1000 + NO_PROGRESS_US, true),
                              (1001 + NO_PROGRESS_US, false)] {
        m.local.measurement_started_us[0].store(entry, Ordering::Release);
        assert_eq!(m.measurements_started_promptly(42, 1000), accepted, "entry={entry}");
    }
    assert!(!m.measurements_started_promptly(42, 0));
    // Another context in the same batch must not hide a missing or late entry.
    m.local.measurement_started_us[0].store(1000, Ordering::Release);
    m.local.reports[1].occupied.store(1, Ordering::Release);
    report(&m, 1, 42, 1, 40_000);
    m.local.measurement_started_us[1].store(0, Ordering::Release);
    assert!(!m.measurements_started_promptly(42, 1000));
    m.local.measurement_started_us[1].store(1001 + NO_PROGRESS_US, Ordering::Release);
    assert!(!m.measurements_started_promptly(42, 1000));
}

#[test]
fn timely_entry_without_device_completion_still_has_a_bounded_report_wait() {
    let m = manager(20.0, false, 500);
    let plan = SharePlan { tokens: 1, time_limit_us: MAX_RUN_US,
        expected_run_us: 500, rest_wait_us: 0, anchor_speed_us: 500 };
    thread::scope(|scope| {
        let run = scope.spawn(|| m.run_local_round(&plan));
        wait_until(|| m.local.state.load(Ordering::Acquire) == STATE_RUNNING);
        m.local.active_workers.store(1, Ordering::Release);
        m.local.reports[0].occupied.store(1, Ordering::Release);
        m.local.tokens_remaining.close();
        wait_until(|| m.local.state.load(Ordering::Acquire) == STATE_MEASURING);
        begin_measurement(&m, 0);
        let started = Instant::now();
        assert_eq!(run.join().unwrap(), (0, 0));
        assert!(started.elapsed() < Duration::from_secs(2));
    });
    assert_eq!(m.local.state.load(Ordering::Acquire), STATE_IDLE);
    assert_eq!(m.current_avg_us, DEFAULT_AVG_US);
}

#[test]
fn retired_reservations_do_not_dilute_completed_worker_reports() {
    let mut m = manager(20.0, false, 500);
    // Ten debits, but only three admitted calls. Two workers report one and
    // two calls respectively. Seven delayed post-check failures emit no work.
    report_tokens(&m, 0, 42, 100, 300, 1);
    report_tokens(&m, 1, 42, 100, 300, 2);
    report_tokens(&m, 2, 41, 100, 9000, 100); // stale batch must be excluded
    let (duration, tokens) = m.aggregate_local_times(42, 10);
    assert_eq!((duration, tokens), (300, 3));
    m.update_local_stats(duration, tokens);
    assert_eq!(m.current_avg_us, 237);
    // A batch with only retired reservations has no useful measurement.
    report_tokens(&m, 0, 43, 100, 300, 0);
    assert_eq!(m.aggregate_local_times(43, 10), (0, 0));
}
