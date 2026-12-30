use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Barrier, mpsc};
use crate::{Call, calls, clear_calls};

#[test]
#[ignore = "manual CPU microbenchmark; excludes native runtime submission"]
fn benchmark_same_stream_admission() {
    let iterations = 100_000u64;
    let c = client(iterations, true);
    let start = Instant::now();
    for _ in 0..iterations {
        c.wait_for_token(6).complete(true);
    }
    let elapsed = start.elapsed();
    assert_eq!(remaining(&c), 0);
    println!("iterations={iterations} elapsed_ns={} ns_per_admission={:.2}",
             elapsed.as_nanos(), elapsed.as_nanos() as f64 / iterations as f64);
    let counter = AtomicU64::new(iterations);
    let start = Instant::now();
    for _ in 0..iterations {
        std::hint::black_box(counter.fetch_sub(1, Ordering::AcqRel));
    }
    println!("atomic_fetch_sub_ns_per_op={:.2}", start.elapsed().as_nanos() as f64 / iterations as f64);
    let start = Instant::now();
    for _ in 0..iterations {
        std::hint::black_box(monotonic_time_us());
    }
    println!("monotonic_clock_ns_per_op={:.2}", start.elapsed().as_nanos() as f64 / iterations as f64);
    let direct = client(iterations, true);
    let start = Instant::now();
    for _ in 0..iterations {
        assert!(direct.try_consume_one_token(42).is_some());
    }
    println!("ticket_debit_ns_per_op={:.2}", start.elapsed().as_nanos() as f64 / iterations as f64);
}

#[test]
#[ignore = "manual CPU contention benchmark; excludes native runtime submission"]
fn benchmark_same_stream_contended() {
    const THREADS: usize = 8;
    const PER_THREAD: u64 = 10_000;
    let c = client(PER_THREAD * THREADS as u64, true);
    let barrier = Arc::new(Barrier::new(THREADS + 1));
    let threads: Vec<_> = (0..THREADS).map(|_| {
        let c = c.clone();
        let barrier = barrier.clone();
        thread::spawn(move || {
            barrier.wait();
            for _ in 0..PER_THREAD {
                c.wait_for_token(6).complete(true);
            }
        })
    }).collect();
    let start = Instant::now();
    barrier.wait();
    for thread in threads { thread.join().unwrap(); }
    let elapsed = start.elapsed();
    let count = PER_THREAD * THREADS as u64;
    assert_eq!(remaining(&c), 0);
    println!("threads={THREADS} iterations={count} elapsed_ns={} ns_per_admission={:.2}",
             elapsed.as_nanos(), elapsed.as_nanos() as f64 / count as f64);
}

#[test]
fn pending_launches_survive_rollover_and_retire_once_on_every_outcome() {
    let c = client(4, true);
    let pending = &c.inner.shmem.procs[0].pending_launches;
    let success = c.wait_for_token(6);
    let failure = c.wait_for_token(7);
    let canceled = c.wait_for_sync_token(None).unwrap();
    let abandoned = c.wait_for_token(6);
    assert_eq!(pending.load(Ordering::Acquire), 4);
    canceled.cancel();
    assert_eq!(pending.load(Ordering::Acquire), 3);
    start_batch(&c, 43, 2);
    let current = c.wait_for_token(6);
    assert_eq!(pending.load(Ordering::Acquire), 4);
    failure.complete(false);
    drop(abandoned);
    success.complete(true);
    assert_eq!(pending.load(Ordering::Acquire), 1);
    c.retire_context(DEFAULT_CONTEXT);
    current.complete(true);
    assert_eq!(pending.load(Ordering::Acquire), 0);
}

#[test]
fn ticket_completion_orders_preserve_outstanding_accounting() {
    for a in 0..4 {
        for b in 0..4 {
            for c in 0..4 {
                for d in 0..4 {
                    let order = [a, b, c, d];
                    if (0..4).any(|i| (i + 1..4).any(|j| order[i] == order[j])) {
                        continue;
                    }
                    let client = client(4, true);
                    let timing = timing(&client);
                    let mut tickets: Vec<_> = (0..4)
                        .map(|_| Some(client.wait_for_token(6)))
                        .collect();
                    for (done, index) in order.into_iter().enumerate() {
                        tickets[index].take().unwrap().complete(true);
                        let state = timing.lock.read().unwrap();
                        let expected = 3 - done as u64;
                        assert_eq!(state.in_flight.load(Ordering::Acquire), expected, "order {order:?}");
                        assert_eq!(state.outstanding_by_stream[&StreamIdentity::new(6, 0)].load(Ordering::Acquire), expected, "order {order:?}");
                        assert_eq!(state.admitted_tokens.load(Ordering::Acquire), 4);
                    }
                }
            }
        }
    }
}

#[test]
fn quota_ledger_matches_alloc_free_and_failure_sequences() {
    const LIMIT: u64 = 20;
    for sequence in 0..4u32.pow(6) {
        let c = client(1, false);
        let shared = c.inner.shmem;
        shared.memory_limit.store(LIMIT, Ordering::Release);
        shared.procs[0].pid.store(std::process::id() as i32, Ordering::Release);
        shared.procs[0].is_active.store(1, Ordering::Release);
        let mut live = Vec::<u64>::new();
        let mut actions = sequence;
        for step in 0..6 {
            match actions % 4 {
                0 | 1 => {
                    let native_success = actions % 4 == 0;
                    let expected = live.len() as u64 * 7;
                    let result = c.check_memory_quota(7);
                    if expected + 7 <= LIMIT {
                        assert_eq!(result, RT_ERROR_NONE, "sequence {sequence}");
                        let handle = 1 + step;
                        c.post_alloc_hbm(handle, 7, if native_success { RT_ERROR_NONE } else { RT_ERROR_MEMORY_ALLOCATION });
                        if native_success { live.push(handle); }
                    } else {
                        assert_eq!(result, RT_ERROR_MEMORY_ALLOCATION, "sequence {sequence}");
                    }
                }
                2 => {
                    if let Some(handle) = live.pop() {
                        c.claim_hbm_free(handle, AllocationKind::Virtual).unwrap().finish(RT_ERROR_NONE);
                    }
                }
                _ => {
                    assert_eq!(c.check_memory_quota(LIMIT + 1), RT_ERROR_MEMORY_ALLOCATION);
                }
            }
            actions /= 4;
            let expected = live.len() as u64 * 7;
            assert_eq!(shared.procs[0].hbm_used[0].load(Ordering::Acquire), expected, "sequence {sequence}, step {step}");
            assert_eq!(ledger_total(shared), Some(expected), "sequence {sequence}, step {step}");
        }
    }
}

fn client(tokens: u64, active: bool) -> SchedulerClient {
    let shmem = Box::leak(Box::new(unsafe { std::mem::zeroed::<LocalContainerShmem>() }));
    shmem.state.store(STATE_RUNNING, Ordering::Release);
    shmem.manager_heartbeat.store(monotonic_time_us(), Ordering::Relaxed);
    shmem.initialized.store(1, Ordering::Release);
    shmem.manager_generation.store(1, Ordering::Release);
    shmem.batch_id.store(42, Ordering::Release);
    assert!(shmem.tokens_remaining.open(42, tokens));
    shmem.active_workers.store(if active {1} else {0}, Ordering::Release);
    shmem.compute_limit.store(50, Ordering::Release);
    shmem.reports[0].cpu_start_us.store(if active {100} else {0}, Ordering::Release);
    shmem.reports[0].occupied.store(1, Ordering::Release);
    shmem.reports[0].pid.store(std::process::id() as i32, Ordering::Release);
    SchedulerClient { inner: Arc::new(SchedulerClientInner {
        owner_pid: std::process::id(),
        shmem, my_proc_idx: 0, physical_id: 0,
        contexts: Mutex::new(HashMap::from([(DEFAULT_CONTEXT, Arc::new(ContextTiming {
            shmem,
            my_slot_idx: 0,
            lock: RwLock::new(InnerLock {
                batch_active: active,
                current_batch_id: if active { 42 } else { 0 },
                generation: 1,
                outstanding_by_stream: if active {
                    HashMap::from([(StreamIdentity::new(6, 0), Arc::new(AtomicU64::new(0)))])
                } else {
                    HashMap::new()
                },
                streams: if active {
                    vec![DispatchStream { stream: StreamIdentity::new(6, 0), submitted: AtomicBool::new(false), replay: AtomicBool::new(false) }]
                } else {
                    Vec::new()
                },
                ..InnerLock::default()
            }),
            retired: AtomicBool::new(false),
            start_event: AtomicU64::new(11),
            sync_tail_for_timing: AtomicBool::new(false),
            tail_events: Mutex::new(Vec::new()),
        }))])),
        collector: OnceLock::new(),
        measurement_lifecycle: Mutex::new(()),
        graph_updates: std::sync::RwLock::new(HashMap::new()),
        device_mappings: Mutex::default(),
        hbm_handle_map:Mutex::new(HashMap::new()), is_stub:false, sched_policy:SchedPolicy::Dynamic,
    }) }
}
fn timing(c: &SchedulerClient) -> Arc<ContextTiming> { c.context_timing(DEFAULT_CONTEXT) }
pub fn remaining(c: &SchedulerClient) -> u64 { c.inner.shmem.tokens_remaining.remaining() }

fn submit(c: &SchedulerClient, stream: u64) {
    c.wait_for_token(stream).complete(true);
}

fn close_batch(c: &SchedulerClient) {
    c.inner.shmem.tokens_remaining.close();
    c.inner.shmem.state.store(STATE_MEASURING, Ordering::Release);
    futex::wake_all(&c.inner.shmem.state);
}

fn start_batch(c: &SchedulerClient, batch: u64, tokens: u64) {
    let shared = c.inner.shmem;
    shared.state.store(STATE_IDLE, Ordering::Release);
    shared.batch_id.store(batch, Ordering::Relaxed);
    shared.active_workers.store(0, Ordering::Relaxed);
    shared.reported_count.store(0, Ordering::Relaxed);
    assert!(shared.tokens_remaining.open(batch, tokens));
    shared.state.store(STATE_RUNNING, Ordering::Release);
    futex::wake_all(&shared.state);
}

fn assert_no_device_wait() {
    assert!(calls().iter().all(|call| !matches!(call, Call::StreamSync(_) | Call::DeviceSync)));
}

fn wait_until(mut predicate: impl FnMut()->bool) {
    let limit=Instant::now()+Duration::from_secs(2);
    while !predicate() { assert!(Instant::now()<limit,"bounded condition wait failed"); thread::yield_now(); }
}
fn waiting_thread(c: SchedulerClient, stream: u64) -> (mpsc::Receiver<()>, thread::JoinHandle<()>) {
    let (ready_tx, ready_rx)=mpsc::channel(); let (tx,rx)=mpsc::channel();
    let join=thread::spawn(move || { ready_tx.send(()).unwrap(); submit(&c, stream); tx.send(()).unwrap(); });
    ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    (rx,join)
}

#[test]
fn spatial_bypasses_all_admission_states_without_borrowing_locking_or_measurement() {
    for state in [STATE_IDLE, STATE_RUNNING, STATE_MEASURING] {
        let mut c = client(17, true);
        Arc::get_mut(&mut c.inner).unwrap().sched_policy = SchedPolicy::Spatial;
        c.inner.shmem.state.store(state, Ordering::Release);
        c.inner.shmem.overdraft_limit.store(10, Ordering::Release);
        let round = c.inner.shmem.overdraft_pool.begin_round().unwrap();
        assert!(c.inner.shmem.overdraft_pool.open_idle(round));
        let pool = c.inner.shmem.overdraft_pool.snapshot();
        let context = timing(&c);let guard = context.lock.write().unwrap();
        let (rx, thread) = waiting_thread(c.clone(), 99);
        rx.recv_timeout(Duration::from_secs(2)).expect("spatial must bypass a held timing writer lock");
        thread.join().unwrap();
        assert_eq!(remaining(&c), 17);
        assert_eq!(c.inner.shmem.overdraft_pool.snapshot(), pool);
        assert_eq!(c.inner.shmem.active_workers.load(Ordering::Acquire), 1);
        assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
        assert_eq!(guard.streams.last().unwrap().stream.handle, 6);
        assert!(calls().is_empty(), "spatial must not invoke measurement events or synchronization");
        drop(guard);
    }
}

fn admission_across_equal_balance_rollover(active: bool, after_cas: bool) {
    use crate::token_observer as observed;
    let c = client(1, active);
    observed::BARRIERS.set((Barrier::new(2), Barrier::new(2))).unwrap();
    observed::PAUSE.store(true, Ordering::Release);
    observed::AFTER_CAS.store(after_cas, Ordering::Release);
    let (rx, thread) = waiting_thread(c.clone(), 6);
    let (reached, resume) = observed::BARRIERS.get().unwrap();
    reached.wait();
    let pending = &c.inner.shmem.procs[0].pending_launches;
    assert_eq!(pending.load(Ordering::Acquire), 1);
    // The manager can advance after its bounded report timeout, even while
    // this context's lock is held. Reproduce its shared-state publication.
    c.inner.shmem.tokens_remaining.close();
    c.inner.shmem.state.store(STATE_MEASURING, Ordering::Release);
    c.inner.shmem.state.store(STATE_IDLE, Ordering::Release);
    c.inner.shmem.batch_id.store(43, Ordering::Relaxed);
    c.inner.shmem.active_workers.store(0, Ordering::Relaxed);
    c.inner.shmem.reported_count.store(0, Ordering::Relaxed);
    assert!(c.inner.shmem.tokens_remaining.open(43, 1));
    c.inner.shmem.state.store(STATE_RUNNING, Ordering::Release);
    resume.wait();
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    thread.join().unwrap();
    assert_eq!(pending.load(Ordering::Acquire), 0);
    let context = timing(&c);
    let lock = context.lock.read().unwrap();
    assert_eq!(lock.current_batch_id, 43,
        "old admission consumed a replacement batch without reinitialization");
    assert_eq!(remaining(&c), 0);
    assert_eq!(c.inner.shmem.active_workers.load(Ordering::Acquire), 1);
    assert!(calls().iter().any(|call| matches!(call, Call::Record(11, 6))));
}

#[test]
fn normal_token_aba_fast_path_retries_and_registers_replacement_batch() {
    admission_across_equal_balance_rollover(true, false);
}

#[test]
fn normal_token_aba_first_ticket_retries_and_registers_replacement_batch() {
    admission_across_equal_balance_rollover(false, false);
}

#[test]
fn normal_token_round_change_after_cas_retries_without_refunding_new_batch() {
    admission_across_equal_balance_rollover(true, true);
}

#[test]
fn normal_token_first_ticket_round_change_after_cas_registers_new_batch() {
    admission_across_equal_balance_rollover(false, true);
}

#[test]
fn take_one_sequential_zero_never_wraps() {
    let c=client(37,true);
    for expected in (0..37).rev() { assert!(c.try_consume_one_token(42).is_some()); assert_eq!(expected,remaining(&c)); }
    for _ in 0..100 { assert!(c.try_consume_one_token(42).is_none()); assert_eq!(0,remaining(&c)); }
    assert_eq!(1,c.inner.shmem.active_workers.load(Ordering::Acquire));
    assert!(calls().is_empty());
}

#[test]
fn exactly_one_contender_can_consume_the_last_ticket() {
    let c = client(1, true);
    let barrier = Arc::new(Barrier::new(33));
    let threads: Vec<_> = (0..32).map(|_| {
        let c = c.clone();
        let barrier = barrier.clone();
        thread::spawn(move || { barrier.wait(); c.try_consume_one_token(42).is_some() })
    }).collect();
    barrier.wait();
    let winners = threads.into_iter().filter_map(|t| t.join().unwrap().then_some(())).count();
    assert_eq!(winners, 1);
    assert_eq!(remaining(&c), 0);
    assert!(c.try_consume_one_token(42).is_none());
}

#[test]
fn concurrent_take_one_conserves_budget_and_never_exposes_wrapped_balance() {
    const BUDGET:u64=10003;
    let c=client(BUDGET,true); let successes=Arc::new(AtomicU64::new(0));
    let barrier=Arc::new(Barrier::new(17)); let done=Arc::new(AtomicBool::new(false));
    let monitor={let c=c.clone();let done=done.clone();thread::spawn(move || {
        while !done.load(Ordering::Acquire) { assert!(remaining(&c)<=BUDGET,"wrapped balance exposed"); thread::yield_now(); }
    })};
    let threads:Vec<_>=(0..16).map(|_| {let c=c.clone();let n=successes.clone();let b=barrier.clone();
        thread::spawn(move || { b.wait(); loop {
            if c.try_consume_one_token(42).is_some() {n.fetch_add(1,Ordering::Relaxed);}
            else if remaining(&c)==0 {break;} // A CAS collision alone is not exhaustion.
        } }) }).collect();
    barrier.wait();for h in threads {h.join().unwrap();}
    done.store(true,Ordering::Release);monitor.join().unwrap();
    assert_eq!(BUDGET,successes.load(Ordering::Acquire)); assert_eq!(0,remaining(&c));
}

#[test]
fn real_wait_many_same_stream_readers_spend_exactly_one_each() {
    let c=client(1600,true); let barrier=Arc::new(Barrier::new(9));
    let threads:Vec<_>=(0..8).map(|_|{let c=c.clone();let b=barrier.clone();thread::spawn(move||{
        b.wait(); for _ in 0..200 {submit(&c, 6);}
    })}).collect();
    barrier.wait();for h in threads {h.join().unwrap();}
    assert_eq!(0,remaining(&c));assert!(calls().is_empty());
    assert_eq!(1,c.inner.shmem.active_workers.load(Ordering::Acquire));
    assert_eq!(0,c.inner.shmem.reported_count.load(Ordering::Acquire));
    assert_eq!(100,c.inner.shmem.reports[0].cpu_start_us.load(Ordering::Acquire));
}

#[test]
fn same_stream_fast_path_succeeds_while_another_read_guard_is_held() {
    let c=client(2,true);let context=timing(&c);let guard=context.lock.read().unwrap();
    let (rx,h)=waiting_thread(c.clone(),6);
    rx.recv_timeout(Duration::from_secs(2)).expect("read fast path must not require write lock");
    assert_eq!(1,remaining(&c));assert!(calls().is_empty());
    assert_eq!(42,guard.current_batch_id);assert_eq!(6,guard.streams.last().unwrap().stream.handle);
    assert_eq!(100, c.inner.shmem.reports[0].cpu_start_us.load(Ordering::Acquire));drop(guard);h.join().unwrap();
}

#[test]
fn different_stream_requires_writer_and_preserves_current_batch_events() {
    let c=client(2,true);let context=timing(&c);let guard=context.lock.read().unwrap();
    let (rx,h)=waiting_thread(c.clone(),7);
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());assert_eq!(2,remaining(&c));
    drop(guard);rx.recv_timeout(Duration::from_secs(2)).unwrap();h.join().unwrap();
    assert_eq!(1,remaining(&c));assert_eq!(7,timing(&c).lock.read().unwrap().streams.last().unwrap().stream.handle);
    assert!(calls().is_empty());assert_eq!(1,c.inner.shmem.active_workers.load(Ordering::Acquire));
}

#[test]
fn new_batch_requires_writer_and_records_one_new_start_event() {
    let c=client(2,true);c.inner.shmem.batch_id.store(43,Ordering::Release);
    assert!(c.inner.shmem.tokens_remaining.open(43, 2));
    c.inner.shmem.active_workers.store(0,Ordering::Release);
    let context=timing(&c);let guard=context.lock.read().unwrap();let (rx,h)=waiting_thread(c.clone(),6);
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());assert_eq!(2,remaining(&c));
    drop(guard);rx.recv_timeout(Duration::from_secs(2)).unwrap();h.join().unwrap();
    assert_eq!(1,remaining(&c));assert!(calls().iter().any(|call| matches!(call, Call::Record(11, 6))));
    let context=timing(&c);let lock=context.lock.read().unwrap();assert_eq!(43,lock.current_batch_id);assert!(lock.batch_active);
    assert_eq!(1,c.inner.shmem.active_workers.load(Ordering::Acquire));
    assert_eq!(0,c.inner.shmem.reported_count.load(Ordering::Acquire));
}

#[test]
fn try_read_failure_drops_guard_and_enters_writer_without_upgrade_deadlock() {
    let c=client(2,true);let context=timing(&c);let guard=context.lock.write().unwrap();
    let (rx,h)=waiting_thread(c.clone(),6);
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());assert_eq!(2,remaining(&c));
    drop(guard);rx.recv_timeout(Duration::from_secs(2)).unwrap();h.join().unwrap();
    assert_eq!(1,remaining(&c));assert!(calls().is_empty());
}

#[test]
fn no_ticket_wait_is_not_fail_open_and_new_batch_spends_its_own_ticket() {
    let c=client(0,true);let (rx,h)=waiting_thread(c.clone(),6);
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());assert_eq!(0,remaining(&c));
    c.inner.shmem.state.store(STATE_IDLE,Ordering::Release);
    c.inner.shmem.batch_id.store(43,Ordering::Relaxed);
    c.inner.shmem.active_workers.store(0,Ordering::Relaxed);
    assert!(c.inner.shmem.tokens_remaining.open(43, 1));
    c.inner.shmem.state.store(STATE_RUNNING,Ordering::Release);futex::wake_all(&c.inner.shmem.state);
    rx.recv_timeout(Duration::from_secs(2)).unwrap();h.join().unwrap();
    assert_eq!(0,remaining(&c));assert_eq!(43,timing(&c).lock.read().unwrap().current_batch_id);
    assert!(calls().iter().any(|call| matches!(call, Call::Record(11, 6))));
}

#[test]
fn measuring_waits_for_the_single_stream_tail_and_publishes_once() {
    let c = client(1, false);
    submit(&c, 6);
    clear_calls();
    let context = timing(&c);
    let guard = context.lock.read().unwrap();
    close_batch(&c);
    let (rx, thread) = waiting_thread(c.clone(), 6);
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
    assert!(calls().is_empty());
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
    drop(guard);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire), 42);
    assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 2500);
    assert!(calls().iter().any(|call| matches!(call, Call::Record(_, 6))));
    assert!(calls().iter().any(|call| matches!(call, Call::Query(_))));
    assert_no_device_wait();
    assert!(rx.try_recv().is_err());
    start_batch(&c, 43, 1);
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    thread.join().unwrap();
    assert_eq!(remaining(&c), 0);
    assert_eq!(c.inner.shmem.active_workers.load(Ordering::Acquire), 1);
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
}

fn pending_stream_measurement(start_running: bool) {
    use crate::wait_observer as observed;
    let c = client(1, false);
    submit(&c, 6);
    clear_calls();
    if !start_running {
        close_batch(&c);
    }
    let unlocks = observed::WRITE_UNLOCKS.load(Ordering::Acquire);
    let (rx, thread) = waiting_thread(c.clone(), 7);
    if start_running {
        wait_until(|| observed::WRITE_UNLOCKS.load(Ordering::Acquire) > unlocks);
        assert!(rx.try_recv().is_err());
        close_batch(&c);
    }
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    let trace = calls();
    assert_eq!(c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire), 42);
    assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 2500);
    assert!(trace.iter().any(|call| matches!(call, Call::Record(_, 6))));
    assert!(trace.iter().all(|call| !matches!(call, Call::Record(_, 7))));
    assert!(rx.try_recv().is_err(), "measurement must not admit stream 7");
    assert_no_device_wait();

    start_batch(&c, 43, 1);
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    thread.join().unwrap();
    let context = timing(&c);
    let lock = context.lock.read().unwrap();
    assert_eq!(lock.current_batch_id, 43);
    assert_eq!(lock.streams.last().unwrap().stream.handle, 7, "new stream is published after admission");
    assert_eq!(remaining(&c), 0);
    assert_eq!(c.inner.shmem.active_workers.load(Ordering::Acquire), 1);
}

#[test]
fn pending_stream_switch_measures_previous_batch_stream() {
    pending_stream_measurement(false);
}

#[test]
fn pending_stream_switch_waits_without_tokens_before_measuring_previous_stream() {
    pending_stream_measurement(true);
}

#[test]
fn pending_stream_switch_preserves_attribution_until_woken_and_admitted() {
    use crate::wait_observer as observed;
    let c = client(0, true);
    c.inner.shmem.state.store(STATE_IDLE, Ordering::Release);
    observed::REGION.set(c.inner.shmem).unwrap();
    let (rx, thread) = waiting_thread(c.clone(), 7);
    wait_until(|| observed::WAIT_CALLS.load(Ordering::Acquire) > 0);
    let pending_stream = timing(&c).lock.read().unwrap().streams.last().unwrap().stream.handle;
    assert!(rx.try_recv().is_err());
    assert!(calls().is_empty());
    observed::publish_next_batch();
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    thread.join().unwrap();
    assert_eq!(pending_stream, 6, "a waiting request must not change batch attribution");
    let context = timing(&c);
    let lock = context.lock.read().unwrap();
    assert_eq!(lock.streams.last().unwrap().stream.handle, 7);
    assert_eq!(lock.current_batch_id, 43);
    assert_eq!(remaining(&c), 0);
    assert!(calls().iter().any(|call| matches!(call, Call::Record(11, 7))));
}

#[test]
fn waiting_writer_progresses_under_continuous_same_stream_readers() {
    let c=client(1_000_000,true);let stop=Arc::new(AtomicBool::new(false));let attempts=Arc::new(AtomicU64::new(0));
    let readers:Vec<_>=(0..8).map(|_|{let c=c.clone();let stop=stop.clone();let n=attempts.clone();thread::spawn(move||{
        while !stop.load(Ordering::Acquire) {let _=c.try_same_stream_token(6);n.fetch_add(1,Ordering::Relaxed);}
    })}).collect();
    wait_until(||attempts.load(Ordering::Acquire)>1000);
    let (tx,rx)=mpsc::channel();let writer={let c=c.clone();thread::spawn(move||{
        let context=timing(&c);let mut g=context.lock.write().unwrap();g.streams.last_mut().unwrap().stream.handle = 7;tx.send(()).unwrap();
    })};
    let outcome=rx.recv_timeout(Duration::from_secs(2));stop.store(true,Ordering::Release);
    for h in readers {h.join().unwrap();}writer.join().unwrap();outcome.expect("writer did not progress on tested platform");
    assert_eq!(7,timing(&c).lock.read().unwrap().streams.last().unwrap().stream.handle);
}

#[test]
fn all_five_actual_hook_wrappers_charge_before_native_and_keep_one_process_report() {
    let c=client(5,false);crate::CLIENT.set(c.clone()).unwrap();
    let entries:[(&str,fn()->u64);5]=[
        ("rtAicpuKernelLaunchExWithArgs",||crate::actual_hook::rtAicpuKernelLaunchExWithArgs(1,2,3,4,5,6,7)),
        ("rtAicpuKernelLaunchWithFlag",||crate::actual_hook::rtAicpuKernelLaunchWithFlag(1,2,3,4,6,7)),
        ("rtKernelLaunchWithFlagV2",||crate::actual_hook::rtKernelLaunchWithFlagV2(1,2,3,4,6,7,8)),
        ("rtKernelLaunchWithHandleV2",||crate::actual_hook::rtKernelLaunchWithHandleV2(1,2,3,4,5,6,7)),
        ("rtModelExecute",||crate::actual_hook::rtModelExecute(1,6,7)),
    ];
    for (i,(name,entry)) in entries.into_iter().enumerate() {
        assert_eq!(89,entry());
        assert!(matches!(calls().last(),Some(Call::Native(actual,_,tokens)) if *actual==name && *tokens==4-i as u64));
    }
    assert_eq!(0,remaining(&c));assert_eq!(1,calls().iter().filter(|x|matches!(x,Call::Record(_, _))).count());
    assert_eq!(5,calls().iter().filter(|x|matches!(x,Call::Native(_,_,_))).count());
    assert_eq!(1,c.inner.shmem.active_workers.load(Ordering::Acquire));
    assert_eq!(0,c.inner.shmem.reported_count.load(Ordering::Acquire));
    assert_eq!(1,c.inner.shmem.reports.iter().filter(|r|r.occupied.load(Ordering::Acquire)!=0).count());
}

#[test]
fn shared_memory_abi_preserves_monitor_offsets_and_appends_measurement_entries() {
    assert_eq!(6768,std::mem::size_of::<LocalContainerShmem>());
    assert_eq!(6256,std::mem::offset_of!(LocalContainerShmem,measurement_started_us));
    assert_eq!(1080,std::mem::offset_of!(LocalContainerShmem,procs));
    assert_eq!(6224,std::mem::offset_of!(LocalContainerShmem,overdraft_pool));
}

#[test]
fn inactive_or_mismatched_state_never_uses_the_read_fast_path() {
    let c = client(5, true);
    for state in [STATE_IDLE, STATE_MEASURING, u32::MAX] {
        c.inner.shmem.state.store(state, Ordering::Release);
        assert!(!c.try_same_stream_token(6));
        assert_eq!(remaining(&c), 5);
    }
    c.inner.shmem.state.store(STATE_RUNNING, Ordering::Release);
    c.inner.shmem.batch_id.store(43, Ordering::Release);
    assert!(!c.try_same_stream_token(6));
    c.inner.shmem.batch_id.store(42, Ordering::Release);
    assert!(!c.try_same_stream_token(7));
    timing(&c).lock.write().unwrap().batch_active = false;
    assert!(!c.try_same_stream_token(6));
    assert_eq!(remaining(&c), 5);
    assert!(calls().is_empty());
}

#[test]
fn poisoned_writer_does_not_admit_or_consume_a_ticket() {
    let c = client(5, true);
    let poisoned = c.clone();
    assert!(thread::spawn(move || {
        let context = timing(&poisoned);let _guard = context.lock.write().unwrap();
        panic!("inject writer failure");
    }).join().is_err());
    assert!(!c.try_same_stream_token(6));
    assert!(std::panic::catch_unwind(|| c.wait_for_token(6)).is_err());
    assert_eq!(remaining(&c), 5);
    assert!(calls().is_empty());
}

fn state_change_race(state: u32, after_unlock: bool) {
    use crate::wait_observer as observed;
    let c = client(0, state == STATE_MEASURING);
    observed::REGION.set(c.inner.shmem).unwrap();
    c.inner.shmem.state.store(state, Ordering::Release);
    if after_unlock { observed::CHANGE_AFTER_UNLOCK.store(true, Ordering::Release); }
    else { observed::CHANGE_BEFORE_SYSCALL.store(true, Ordering::Release); }
    submit(&c, 6);
    assert_eq!(remaining(&c), 0, "one ticket consumed in the new batch");
    assert_eq!(timing(&c).lock.read().unwrap().current_batch_id, 43);
    assert_eq!(c.inner.shmem.active_workers.load(Ordering::Acquire), 1);
    assert_eq!(observed::WAIT_CALLS.load(Ordering::Acquire), if after_unlock { 0 } else { 1 });
    if !after_unlock { assert_eq!(observed::WAIT_ERRNO.load(Ordering::Acquire), libc::EAGAIN); }
    assert!(calls().iter().any(|call| matches!(call, Call::Record(11, 6))));
    assert_no_device_wait();
}

#[test] fn idle_changed_after_unlock_skips_futex() { state_change_race(STATE_IDLE, true); }
#[test] fn measuring_changed_after_unlock_skips_futex() { state_change_race(STATE_MEASURING, true); }
#[test] fn idle_check_to_syscall_race_still_returns_eagain() { state_change_race(STATE_IDLE, false); }
#[test] fn measuring_check_to_syscall_race_still_returns_eagain() { state_change_race(STATE_MEASURING, false); }

#[test]
fn unchanged_idle_state_really_blocks_in_linux_futex_until_woken() {
    use crate::wait_observer as observed;
    let c = client(0, false);
    observed::REGION.set(c.inner.shmem).unwrap();
    c.inner.shmem.state.store(STATE_IDLE, Ordering::Release);
    let (rx, thread) = waiting_thread(c.clone(), 6);
    wait_until(|| {
        let tid = observed::WAIT_TID.load(Ordering::Acquire);
        tid > 0 && std::fs::read_to_string(format!("/proc/self/task/{tid}/wchan"))
            .unwrap_or_default().contains("futex")
    });
    assert!(rx.try_recv().is_err());
    assert_eq!(remaining(&c), 0);
    observed::publish_next_batch();
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    thread.join().unwrap();
    assert_eq!(remaining(&c), 0);
    assert!(observed::WAIT_CALLS.load(Ordering::Acquire) > 0);
    assert!(calls().iter().any(|call| matches!(call, Call::Record(11, 6))));
}


#[test]
fn synchronous_expiry_after_reservation_cancels_only_undispatched_work() {
    use crate::token_observer as observed;
    let mut c = client(1, false);
    Arc::get_mut(&mut c.inner).unwrap().sched_policy = SchedPolicy::Fixed;
    assert!(crate::CLIENT.set(c.clone()).is_ok());
    observed::BARRIERS.set((Barrier::new(2), Barrier::new(2))).unwrap();
    observed::AFTER_CAS.store(true, Ordering::Release);
    observed::PAUSE.store(true, Ordering::Release);
    let launch = thread::spawn(|| crate::host_args::submit_sync_model(10, |_| panic!("late dispatch")));
    let (reached, resume) = observed::BARRIERS.get().unwrap();
    reached.wait();
    assert_eq!(remaining(&c), 0);
    thread::sleep(Duration::from_millis(20));
    resume.wait();
    assert_eq!(launch.join().unwrap(), 107019);
    assert_eq!(remaining(&c), 1);
    let ctx = timing(&c);
    let lock = ctx.lock.read().unwrap();
    assert_eq!(lock.admitted_tokens.load(Ordering::Acquire), 0);
    assert_eq!(lock.in_flight.load(Ordering::Acquire), 0);
    assert!(!lock.uncertain.load(Ordering::Acquire));
    drop(lock);
    assert_eq!(crate::host_args::submit_sync_model(1000, |_| -61), -61);
    assert_eq!(remaining(&c), 0);
    assert!(ctx.lock.read().unwrap().uncertain.load(Ordering::Acquire));
}

#[test]
fn canceled_sync_ticket_preserves_reports_and_stays_in_its_batch() {
    let mut c = client(2, false);
    Arc::get_mut(&mut c.inner).unwrap().sched_policy = SchedPolicy::Fixed;
    let shared = c.inner.shmem;
    c.wait_for_sync_token(None).unwrap().cancel();
    assert_eq!(remaining(&c), 2);
    close_batch(&c);
    wait_until(|| shared.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(shared.admitted_tokens[0].load(Ordering::Acquire), 0);
    start_batch(&c, 43, 2);
    submit(&c, 6);
    c.wait_for_sync_token(None).unwrap().cancel();
    close_batch(&c);
    wait_until(|| shared.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(shared.admitted_tokens[0].load(Ordering::Acquire), 1);
    assert_eq!(shared.reports[0].duration_us.load(Ordering::Acquire), 2500);
    start_batch(&c, 44, 2);
    let stale = c.wait_for_sync_token(None).unwrap();
    start_batch(&c, 45, 1);
    stale.cancel();
    assert_eq!(remaining(&c), 1);
}

#[test]
fn synchronous_replay_deadline_prevents_late_debits() {
    let c = client(2, false);
    c.wait_for_sync_token(None).unwrap().complete(true);
    assert!(c.wait_for_sync_token(Some(Instant::now())).is_none());
    assert_eq!(remaining(&c), 1);
    let ctx = timing(&c);
    let guard = ctx.lock.write().unwrap();
    let deadline = Instant::now() + Duration::from_millis(5);
    assert!(c.wait_for_sync_token(Some(deadline)).is_none());
    drop(guard);
    assert_eq!(remaining(&c), 1);
    let updates = c.inner.graph_updates.write().unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    c.wait_for_sync_token(Some(deadline)).unwrap().complete(true);
    drop(updates);
    assert_eq!(remaining(&c), 0);
    for state in [STATE_RUNNING, STATE_MEASURING, STATE_IDLE] {
        c.inner.shmem.state.store(state, Ordering::Release);
        let deadline = Instant::now() + Duration::from_millis(2);
        assert!(c.wait_for_sync_token(Some(deadline)).is_none());
        assert!(Instant::now() >= deadline);
    }
}

#[test]
fn synchronous_replay_is_independent_of_default_stream_updates_and_timing() {
    let c = client(1, false);
    assert_eq!(c.graph_task_update(|| 0.into(), true, || 0), 0);
    let ticket = c.wait_for_stream_token(|| StreamIdentity::SYNCHRONOUS);
    assert_eq!(remaining(&c), 0);
    assert_eq!(c.graph_task_update(|| 0.into(), false, || 0), 0);
    close_batch(&c);
    ticket.complete(true);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 0);
    assert!(!calls().iter().any(|call| matches!(call, Call::Record(..))));
}

#[test]
fn synchronous_replay_preserves_async_tails_in_a_mixed_batch() {
    let streams: Vec<_> = (1..=MAX_MEASURED_STREAMS as u64).collect();
    for sync_first in [true, false] {
        let c = client(streams.len() as u64 + 1, false);
        let sync = || c.wait_for_stream_token(|| StreamIdentity::SYNCHRONOUS).complete(true);
        if sync_first { sync(); }
        for &stream in &streams { submit(&c, stream); }
        if !sync_first { sync(); }
        assert_eq!(remaining(&c), 0);
        clear_calls();
        close_batch(&c);
        wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
        assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 0);
        let tails: Vec<_> = calls().into_iter().filter_map(|call| match call {
            Call::Record(_, stream) => Some(stream),
            _ => None,
        }).collect();
        assert_eq!(tails, streams);
    }
}

#[test]
fn default_stream_reports_after_its_context_tail_completes() {
    let c = client(1, false);
    let context = 101;
    crate::externed_api::set_context(context);
    let stream = crate::externed_api::default_stream_handle(context);
    submit(&c, 0);
    let timing = c.context_timing(context);
    let start = timing.start_event.load(Ordering::Relaxed);
    crate::externed_api::hold_stream(stream);
    crate::externed_api::complete_event(start);
    close_batch(&c);
    let mut tail = None;
    wait_until(|| {
        tail = calls().into_iter().find_map(|call| match call {
            Call::Record(event, target) if target == stream && event != start => Some(event),
            _ => None,
        });
        tail.is_some()
    });
    let tail = tail.unwrap();
    wait_until(|| {
        calls().iter().filter(|call| matches!(call, Call::Query(event) if *event == tail)).count() >= 2
    });
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
    crate::externed_api::complete_stream(stream);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(c.inner.shmem.reports[timing.my_slot_idx].batch_id.load(Ordering::Acquire), 42);
    assert!(calls().iter().all(|call| !matches!(call, Call::Record(_, 0))));
    assert_no_device_wait();
}

#[test]
fn capturing_stream_without_a_tail_remains_unreported() {
    let c = client(1, false);
    crate::externed_api::CAPTURE_STATUS.store(1, Ordering::Release);
    submit(&c, 6);
    close_batch(&c);
    let (rx, thread) = waiting_thread(c.clone(), 6);
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
    wait_until(|| c.inner.shmem.measurement_started_us[0].load(Ordering::Acquire) != 0);
    let context = timing(&c);
    wait_until(|| matches!(context.lock.read().unwrap().measurement, Measurement::Available));
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
    assert!(calls().iter().all(|call| !matches!(call, Call::Record(_, 6))));
    assert_no_device_wait();
    crate::externed_api::CAPTURE_STATUS.store(0, Ordering::Release);
    start_batch(&c, 43, 1);
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    thread.join().unwrap();
}

#[test]
fn event_query_error_keeps_the_batch_unreported() {
    let c = client(1, false);
    submit(&c, 6);
    crate::externed_api::FAIL_QUERY.store(true, Ordering::Release);
    close_batch(&c);
    wait_until(|| calls().iter().any(|call| matches!(call, Call::Query(_))));
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
    assert_no_device_wait();
}

#[test]
fn partial_dynamic_batch_retires_its_start_without_recording_a_tail() {
    let c = client(2, false);
    submit(&c, 6);
    crate::externed_api::hold_stream(6);
    clear_calls();
    let shared = c.inner.shmem;
    assert_eq!(shared.tokens_remaining.close(), 1);
    shared.state.store(STATE_IDLE, Ordering::Release);
    futex::wake_all(&shared.state);
    wait_until(|| calls().iter().any(|call| matches!(call, Call::Query(11))));
    assert!(!calls().iter().any(|call| matches!(call, Call::Record(_, _))));
    assert_eq!(shared.reported_count.load(Ordering::Acquire), 0);
    crate::externed_api::complete_stream(6);
    let context = timing(&c);
    wait_until(|| matches!(context.lock.read().unwrap().measurement, Measurement::Available));
    start_batch(&c, 43, 1);
    submit(&c, 6);
    close_batch(&c);
    wait_until(|| shared.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(shared.reports[0].batch_id.load(Ordering::Acquire), 43);
    assert_eq!(shared.reports[0].duration_us.load(Ordering::Acquire), 2500);
    assert_no_device_wait();
}

#[test]
fn missing_event_query_reserves_events_until_completion_can_be_known() {
    let c = client(1, false);
    submit(&c, 6);
    crate::externed_api::hold_stream(6);
    crate::externed_api::QUERY_UNAVAILABLE.store(true, Ordering::Release);
    close_batch(&c);

    let context = timing(&c);
    wait_until(|| {
        let measurement = &context.lock.read().unwrap().measurement;
        assert!(!matches!(measurement, Measurement::Unavailable));
        matches!(measurement, Measurement::Pending(_))
            && calls().iter().any(|call| matches!(call, Call::Query(_)))
    });
    let recorded = calls().iter().filter(|call| matches!(call, Call::Record(_, _))).count();
    let queried = calls().iter().filter(|call| matches!(call, Call::Query(_))).count();
    assert_eq!(recorded, 2);
    assert!(queried > 0);
    start_batch(&c, 43, 1);
    submit(&c, 6);
    assert_eq!(calls().iter().filter(|call| matches!(call, Call::Record(_, _))).count(), recorded);

    crate::externed_api::QUERY_UNAVAILABLE.store(false, Ordering::Release);
    wait_until(|| calls().iter().filter(|call| matches!(call, Call::Query(_))).count() > queried);
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
    assert_eq!(calls().iter().filter(|call| matches!(call, Call::Record(_, _))).count(), recorded);
    crate::externed_api::complete_stream(6);
    wait_until(|| matches!(context.lock.read().unwrap().measurement, Measurement::Available));
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);

    start_batch(&c, 44, 1);
    submit(&c, 6);
    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire), 44);
    assert_no_device_wait();
}

#[test]
fn graph_multistream_waits_without_injecting_a_replay_tail() {
    let c = client(3, false);
    crate::CLIENT.set(c.clone()).unwrap();
    assert!(crate::NATIVE_OVERRIDE.set(|_, _| Some(0)).is_ok());
    assert_eq!(crate::actual_hook::rtModelExecute(0, 6, 0), 0);
    submit(&c, 7);
    submit(&c, 6);
    assert_eq!(remaining(&c), 0);
    crate::externed_api::hold_stream(6);
    crate::externed_api::hold_stream(7);
    crate::externed_api::complete_event(11);
    clear_calls();
    close_batch(&c);
    wait_until(|| {
        let trace = calls();
        trace.iter().any(|x| matches!(x, Call::Record(event, 7) if trace.contains(&Call::Query(*event))))
    });
    assert!(!calls().iter().any(|x| matches!(x, Call::Record(_, 6))));
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
    crate::externed_api::complete_stream(7);
    wait_until(|| calls().contains(&Call::StreamQuery(6)));
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
    crate::externed_api::complete_stream(6);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(c.inner.shmem.admitted_tokens[0].load(Ordering::Acquire), 3);
    assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 0);
    assert!(calls().iter().all(|x| !matches!(x, Call::EventSync(..) | Call::Elapsed(..))));
    assert_no_device_wait();
}

#[test]
fn host_args_inherits_only_successful_replays_on_its_own_stream() {
    let c = client(4, false);
    crate::CLIENT.set(c.clone()).unwrap();
    assert!(crate::NATIVE_OVERRIDE.set(|name, args| match name {
        "rtModelExecute" if args[1] == 8 => Some(17),
        "rtModelExecute" | "aclmdlRIExecuteAsync" => Some(0),
        _ => None,
    }).is_ok());
    for (outer, inner, expected) in [(6, 6, 0), (7, 9, 0), (8, 8, 17)] {
        let result = crate::host_args::submit_acl_launch(outer, LaunchKind::Kernel, || true, || {
            assert_eq!(crate::actual_hook::rtModelExecute(1, inner, 0), expected);
            0
        });
        assert_eq!(result, 0);
    }
    let result = crate::host_args::submit_acl_launch(10, LaunchKind::Kernel, || true, || {
        unsafe { crate::actual_hook::aclmdlRIExecuteAsync(1 as _, 10 as _) }
    });
    assert_eq!(result, 0);
    assert_eq!(remaining(&c), 0);
    clear_calls();
    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    let trace = calls();
    for stream in [6, 10] {
        assert!(trace.contains(&Call::StreamQuery(stream)));
        assert!(!trace.iter().any(|x| matches!(x, Call::Record(_, s) if *s == stream)));
    }
    for stream in [7, 8] {
        assert!(trace.iter().any(|x| matches!(x, Call::Record(_, s) if *s == stream)));
    }
    assert_eq!(c.inner.shmem.admitted_tokens[0].load(Ordering::Acquire), 4);
    assert_no_device_wait();
}

#[test]
fn waiting_for_replay_does_not_requery_completed_events() {
    let c = client(MAX_MEASURED_STREAMS as u64, false);
    c.wait_for_token(42).complete_as(true, LaunchKind::Replay);
    for stream in 1..MAX_MEASURED_STREAMS as u64 { submit(&c, stream); }
    crate::externed_api::hold_stream(42);
    crate::externed_api::complete_event(11);
    close_batch(&c);
    wait_until(|| calls().iter().filter(|x| matches!(x, Call::StreamQuery(42))).count() >= 3);
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
    crate::externed_api::complete_stream(42);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(calls().iter().filter(|x| matches!(x, Call::Query(_))).count(), MAX_MEASURED_STREAMS);
    assert_no_device_wait();
}

#[test]
fn delegated_acl_replay_waits_for_both_graph_streams_and_charges_once() {
    let c = client(2, false);
    crate::CLIENT.set(c.clone()).unwrap();
    assert!(crate::NATIVE_OVERRIDE.set(|name, args| match name {
        "aclmdlRIExecuteAsync" => Some(crate::actual_hook::rtModelExecute(args[0], args[1], 0)),
        "rtModelExecute" => Some(0),
        _ => None,
    }).is_ok());
    for stream in [6, 7] {
        assert_eq!(unsafe { crate::actual_hook::aclmdlRIExecuteAsync(1 as _, stream as _) }, 0);
    }
    assert_eq!(remaining(&c), 0);
    assert_eq!(calls().iter().filter(|x| matches!(x, Call::Native("rtModelExecute", _, _))).count(), 2);
    clear_calls();
    crate::externed_api::hold_stream(6);
    crate::externed_api::complete_event(11);
    close_batch(&c);
    wait_until(|| calls().contains(&Call::StreamQuery(6)));
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
    crate::externed_api::complete_stream(6);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert!(calls().contains(&Call::StreamQuery(7)));
    assert!(!calls().iter().any(|x| matches!(x, Call::Record(_, _))));
    assert_eq!(c.inner.shmem.admitted_tokens[0].load(Ordering::Acquire), 2);
    assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 0);
    assert_no_device_wait();
}

#[test]
fn failed_replay_query_drops_only_the_current_sample() {
    let c = client(2, false);
    let context = timing(&c);
    submit(&c, 7);
    c.wait_for_token(6).complete_as(true, LaunchKind::Replay);
    crate::externed_api::FAIL_STREAM_QUERY.store(true, Ordering::Release);
    close_batch(&c);
    wait_until(|| calls().contains(&Call::StreamQuery(6)));
    wait_until(|| matches!(context.lock.read().unwrap().measurement, Measurement::Available));
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
    crate::externed_api::FAIL_STREAM_QUERY.store(false, Ordering::Release);
    start_batch(&c, 43, 1);
    c.wait_for_token(6).complete_as(true, LaunchKind::Replay);
    clear_calls();
    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert!(calls().iter().any(|x| matches!(x, Call::Record(_, 6))));
    assert!(!calls().contains(&Call::StreamQuery(6)));
    assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 2500);
    assert_no_device_wait();
}

#[test]
fn pending_replay_stops_querying_a_retired_stream() {
    let c = client(2, false);
    let context = timing(&c);
    submit(&c, 7);
    c.wait_for_token(6).complete_as(true, LaunchKind::Replay);
    crate::externed_api::hold_stream(6);
    close_batch(&c);
    wait_until(|| calls().contains(&Call::StreamQuery(6)));
    {
        let _paused = c.pause_measurement();
        c.retire_stream(StreamIdentity::new(6, 0));
        clear_calls();
    }
    wait_until(|| matches!(context.lock.read().unwrap().measurement, Measurement::Available));
    assert!(!calls().contains(&Call::StreamQuery(6)));
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
    assert_no_device_wait();
}

#[test]
fn pending_replay_cannot_block_or_report_into_a_new_batch() {
    let c = client(2, false);
    let context = timing(&c);
    submit(&c, 7);
    c.wait_for_token(6).complete_as(true, LaunchKind::Replay);
    crate::externed_api::hold_stream(6);
    close_batch(&c);
    wait_until(|| calls().contains(&Call::StreamQuery(6)));
    let (rx, thread) = waiting_thread(c.clone(), 8);
    {
        let _paused = c.pause_measurement();
        start_batch(&c, 43, 1);
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        thread.join().unwrap();
        clear_calls();
    }
    wait_until(|| matches!(context.lock.read().unwrap().measurement, Measurement::Available));
    assert!(!calls().contains(&Call::StreamQuery(6)));
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire), 43);
    assert_eq!(c.inner.shmem.admitted_tokens[0].load(Ordering::Acquire), 1);
    assert_no_device_wait();
}

#[test]
fn accepted_stream_switch_waits_for_all_tails_without_training() {
    let mut c = client(3, false);
    Arc::get_mut(&mut c.inner).unwrap().sched_policy = SchedPolicy::Overdraft;
    submit(&c, 6);
    submit(&c, 7);
    submit(&c, 6);
    clear_calls();
    crate::externed_api::hold_stream(7);

    close_batch(&c);
    wait_until(|| {
        let trace = calls();
        [6, 7].into_iter().all(|stream| trace.iter().any(|call| {
            matches!(call, Call::Record(event, target) if *target == stream && trace.contains(&Call::Query(*event)))
        }))
    });
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
    assert_no_device_wait();

    crate::externed_api::complete_stream(7);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire), 42);
    assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 0);
    assert_eq!(c.inner.shmem.admitted_tokens[0].load(Ordering::Acquire), 3);
}

#[test]
fn late_multistream_tail_cannot_block_next_submission_or_publish_old_batch() {
    let mut c = client(2, false);
    Arc::get_mut(&mut c.inner).unwrap().sched_policy = SchedPolicy::Overdraft;
    submit(&c, 6);
    submit(&c, 7);
    clear_calls();
    crate::externed_api::hold_stream(7);
    close_batch(&c);
    wait_until(|| calls().iter().any(|call| matches!(call, Call::Record(_, 7))));
    let (rx, thread) = waiting_thread(c.clone(), 8);

    start_batch(&c, 43, 1);
    rx.recv_timeout(Duration::from_secs(2)).expect("a waiting tail blocked the launch queue");
    thread.join().unwrap();
    crate::externed_api::complete_stream(7);
    let context = timing(&c);
    wait_until(|| matches!(context.lock.read().unwrap().measurement, Measurement::Available));
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
    assert_eq!(c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire), 0);
    assert_no_device_wait();
}

fn replacement_batch_duration(new_stream: u64, old_call_pending: bool, expected_us: u64) {
    let c = client(1, true);
    let mut old = Some(c.wait_for_token(6));
    if !old_call_pending {
        old.take().unwrap().complete(true);
    }
    clear_calls();

    start_batch(&c, 43, 1);
    let new = c.wait_for_token(new_stream);
    assert_eq!(remaining(&c), 0);
    if let Some(old) = old {
        old.complete(true);
    }
    new.complete(true);

    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    let report = &c.inner.shmem.reports[0];
    assert_eq!(report.batch_id.load(Ordering::Acquire), 43);
    assert_eq!(c.inner.shmem.admitted_tokens[0].load(Ordering::Acquire), 1);
    assert_eq!(report.duration_us.load(Ordering::Acquire), expected_us);
    assert_eq!(calls().contains(&Call::Record(11, new_stream)), expected_us > 0);
    assert_no_device_wait();
}

#[test]
fn unresolved_same_stream_launch_suppresses_replacement_batch_timing() {
    replacement_batch_duration(6, true, 0);
}

#[test]
fn completed_same_stream_launch_allows_replacement_batch_timing() {
    replacement_batch_duration(6, false, 2500);
}

#[test]
fn unresolved_other_stream_launch_allows_replacement_batch_timing() {
    replacement_batch_duration(7, true, 2500);
}

#[test]
fn unresolved_idle_overdraft_launch_suppresses_replacement_batch_timing() {
    let mut c = client(0, false);
    Arc::get_mut(&mut c.inner).unwrap().sched_policy = SchedPolicy::Overdraft;
    let shared = c.inner.shmem;
    shared.tokens_remaining.close();
    shared.state.store(STATE_IDLE, Ordering::Release);
    shared.overdraft_limit.store(3, Ordering::Release);
    shared.overdraft_timeout_us.store(60_000_000, Ordering::Release);
    let pool = &shared.overdraft_pool;
    assert!(pool.open_idle(pool.begin_round().unwrap()));
    let dormant = pool.snapshot();
    assert!(pool.try_acquire(dormant, 3, true));

    let overdraft = c.wait_for_token(6);
    assert!(pool.try_acquire(pool.snapshot(), 3, false));
    assert_eq!(pool.snapshot(), dormant, "the Overdraft launch used exactly one token");
    assert_eq!(shared.active_workers.load(Ordering::Acquire), 0);
    assert!(calls().is_empty());

    start_batch(&c, 43, 1);
    submit(&c, 6);
    assert_eq!(remaining(&c), 0);
    overdraft.complete(true);
    close_batch(&c);
    wait_until(|| shared.reported_count.load(Ordering::Acquire) == 1);
    let report = &shared.reports[0];
    assert_eq!(report.batch_id.load(Ordering::Acquire), 43);
    assert_eq!(shared.admitted_tokens[0].load(Ordering::Acquire), 1);
    assert_eq!(report.duration_us.load(Ordering::Acquire), 0);
    assert!(!calls().contains(&Call::Record(11, 6)));
    assert_no_device_wait();
}

#[test]
fn completed_events_recover_device_time_and_reuse_the_tail_in_one_context() {
    use crate::externed_api::{UNSYNCED_ELAPSED_ERROR, complete_stream, hold_stream, set_context};
    let c = client(1, false);
    UNSYNCED_ELAPSED_ERROR.store(107006, Ordering::Release);
    for batch in [42, 43] {
        if batch != 42 {
            start_batch(&c, batch, 1);
        }
        clear_calls();
        submit(&c, 6);
        if batch == 42 {
            hold_stream(6);
        }
        close_batch(&c);
        if batch == 42 {
            wait_until(|| calls().contains(&Call::Query(11)));
            assert!(!calls().iter().any(|x| matches!(x, Call::EventSync(..))));
            complete_stream(6);
        }
        let shared = c.inner.shmem;
        wait_until(|| shared.reported_count.load(Ordering::Acquire) == 1);
        let slot = &shared.reports[0];
        assert_eq!(slot.duration_us.load(Ordering::Acquire), 2500);
        assert_eq!(
            slot.cpu_start_us.load(Ordering::Acquire),
            shmem::REPORT_DEVICE_CLOCK | 4000
        );
        assert_eq!(slot.batch_id.load(Ordering::Acquire), batch);
        assert_eq!(shared.admitted_tokens[0].load(Ordering::Acquire), 1);
        let trace = calls();
        let syncs: Vec<_> = trace
            .iter()
            .filter(|x| matches!(x, Call::EventSync(..)))
            .collect();
        assert_eq!(syncs, [&Call::EventSync(100, 1)]);
        assert_eq!(
            trace
                .iter()
                .filter(|x| matches!(x, Call::Elapsed(..)))
                .count(),
            if batch == 42 { 2 } else { 1 }
        );
        assert_no_device_wait();
    }
    UNSYNCED_ELAPSED_ERROR.store(0, Ordering::Release);
    set_context(101);
    start_batch(&c, 44, 1);
    clear_calls();
    submit(&c, 7);
    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(
        c.inner.shmem.reports[c.context_timing(101).my_slot_idx]
            .duration_us
            .load(Ordering::Acquire),
        2500
    );
    assert!(!calls().iter().any(|x| matches!(x, Call::EventSync(..))));
    assert_no_device_wait();
}

#[test]
fn cached_timing_sync_timeout_falls_back_and_clears_cache() {
    use crate::externed_api::{EVENT_SYNC_ERROR, UNSYNCED_ELAPSED_ERROR};
    let c = client(1, false);
    for (batch, read_error, sync_error, expected_syncs, expected_reads) in [
        (42, 107006, 0, 1, 2),
        (43, 0, 107019, 1, 1),
        (44, 0, 0, 0, 1),
    ] {
        if batch != 42 { start_batch(&c, batch, 1); }
        UNSYNCED_ELAPSED_ERROR.store(read_error, Ordering::Release);
        EVENT_SYNC_ERROR.store(sync_error, Ordering::Release);
        clear_calls();
        submit(&c, 6);
        close_batch(&c);
        let shared = c.inner.shmem;
        wait_until(|| shared.reported_count.load(Ordering::Acquire) == 1);
        assert_eq!(shared.reports[0].duration_us.load(Ordering::Acquire), 2500, "batch {batch}");
        let trace = calls();
        assert_eq!(trace.iter().filter(|x| matches!(x, Call::EventSync(..))).count(), expected_syncs);
        assert_eq!(trace.iter().filter(|x| matches!(x, Call::Elapsed(..))).count(), expected_reads);
        assert_no_device_wait();
    }
}

#[test]
fn persistent_invalid_timestamp_retries_once_and_leaves_the_report_untimed() {
    use crate::externed_api::{SYNCED_ELAPSED_ERROR, UNSYNCED_ELAPSED_ERROR};
    let c = client(1, false);
    UNSYNCED_ELAPSED_ERROR.store(107006, Ordering::Release);
    SYNCED_ELAPSED_ERROR.store(107006, Ordering::Release);
    submit(&c, 6);
    close_batch(&c);
    let shared = c.inner.shmem;
    wait_until(|| shared.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(shared.reports[0].duration_us.load(Ordering::Acquire), 0);
    assert_eq!(shared.reports[0].cpu_start_us.load(Ordering::Acquire), 0);
    assert_eq!(
        calls()
            .iter()
            .filter(|x| matches!(x, Call::EventSync(..)))
            .count(),
        1
    );
    assert_eq!(
        calls()
            .iter()
            .filter(|x| matches!(x, Call::Elapsed(..)))
            .count(),
        2
    );
    assert_no_device_wait();
}

#[test]
fn timestamp_recovery_failure_leaves_the_sample_untimed_and_allows_progress() {
    use crate::externed_api::{EVENT_SYNC_ERROR, UNSYNCED_ELAPSED_ERROR};
    let c = client(1, false);
    for (batch, elapsed_error, sync_error, expected_syncs) in [
        (42, 107006, libc::ENOSYS, 1),
        (43, 107006, 207000, 1),
        (44, 107006, 107019, 1),
        (45, 17, 0, 0),
        (46, 0, 0, 0),
    ] {
        if batch != 42 {
            start_batch(&c, batch, 1);
        }
        UNSYNCED_ELAPSED_ERROR.store(elapsed_error, Ordering::Release);
        EVENT_SYNC_ERROR.store(sync_error, Ordering::Release);
        clear_calls();
        submit(&c, 6);
        close_batch(&c);
        let shared = c.inner.shmem;
        wait_until(|| shared.reported_count.load(Ordering::Acquire) == 1);
        assert_eq!(shared.reports[0].batch_id.load(Ordering::Acquire), batch);
        assert_eq!(
            shared.reports[0].duration_us.load(Ordering::Acquire),
            if elapsed_error == 0 { 2500 } else { 0 }
        );
        assert_eq!(
            calls()
                .iter()
                .filter(|x| matches!(x, Call::EventSync(..)))
                .count(),
            expected_syncs
        );
        assert_eq!(
            calls()
                .iter()
                .filter(|x| matches!(x, Call::Elapsed(..)))
                .count(),
            1
        );
        assert_no_device_wait();
    }
}

#[test]
fn invalid_elapsed_values_are_not_published_as_execution_time() {
    use crate::externed_api::ELAPSED_BITS;
    for value in [f32::NAN, f32::INFINITY, -1.0] {
        clear_calls();
        let c = client(1, false);
        submit(&c, 6);
        ELAPSED_BITS.store(value.to_bits(), Ordering::Release);
        close_batch(&c);
        wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
        assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 0);
        assert_no_device_wait();
    }
    ELAPSED_BITS.store(2.5f32.to_bits(), Ordering::Release);
}

fn ready_manager_fixture() -> (&'static LocalContainerShmem, ManagerConfig, u64) {
    let shared = Box::leak(Box::new(unsafe { std::mem::zeroed::<LocalContainerShmem>() }));
    let config = ManagerConfig {
        global_shm_path: String::new(), local_shm_path: String::new(), physical_device_id: Some(0),
        compute_limit: 50, spatial_groups: None, memory_limit_mb: 1, sched_policy: SchedPolicy::Dynamic,
        overdraft: crate::config::OverdraftConfig { limit:10, timeout_us:5000, poll_interval_us:1000 },
    };
    let now = 5_000_000;
    shared.manager_pid.store(std::process::id() as i32, Ordering::Relaxed);
    shared.manager_generation.store(1, Ordering::Relaxed);
    shared.manager_heartbeat.store(now, Ordering::Relaxed);
    shared.manager_global_idx.store(0, Ordering::Relaxed);
    shared.memory_limit.store(1024 * 1024, Ordering::Relaxed);
    shared.compute_limit.store(50, Ordering::Relaxed);
    shared.policy_id.store(SchedPolicy::Dynamic.shared_id(), Ordering::Relaxed);
    shared.initialized.store(1, Ordering::Release);
    (shared, config, now)
}

#[test]
fn initialized_file_needs_a_live_published_manager_with_matching_limits() {
    let (shared, config, now) = ready_manager_fixture();
    assert!(SchedulerClient::shared_manager_ready(shared, &config, || now));
    shared.manager_pid.store(0, Ordering::Release);
    assert!(!SchedulerClient::shared_manager_ready(shared, &config, || now));
    shared.manager_pid.store(std::process::id() as i32, Ordering::Release);
    shared.manager_generation.store(0, Ordering::Release);
    assert!(!SchedulerClient::shared_manager_ready(shared, &config, || now));
    shared.manager_generation.store(1, Ordering::Release);
    assert!(!SchedulerClient::shared_manager_ready(shared, &config, || now - 1));
    let mut fixed = config.clone();
    fixed.sched_policy = SchedPolicy::Fixed;
    assert!(!SchedulerClient::shared_manager_ready(shared, &fixed, || now));
    assert!(!SchedulerClient::shared_manager_ready(shared, &config,
        || now + crate::config::MANAGER_HEARTBEAT_TIMEOUT_US + 1));
    shared.memory_limit.store(8 * 1024 * 1024, Ordering::Release);
    assert!(!SchedulerClient::shared_manager_ready(shared, &config, || now));
    shared.memory_limit.store(1024 * 1024, Ordering::Release);
    shared.compute_limit.store(100, Ordering::Release);
    assert!(!SchedulerClient::shared_manager_ready(shared, &config, || now));
    shared.compute_limit.store(50, Ordering::Release);
    shared.initialized.store(0, Ordering::Release);
    assert!(!SchedulerClient::shared_manager_ready(shared, &config, || now));
    shared.initialized.store(1, Ordering::Release);
    assert!(SchedulerClient::shared_manager_ready(shared, &config, || now));
}

#[test]
fn manager_readiness_distinguishes_compute_and_memory_only_domains() {
    let (shared, mut config, now) = ready_manager_fixture();
    shared.manager_global_idx.store(-1, Ordering::Release);
    assert!(!SchedulerClient::shared_manager_ready(shared, &config, || now));
    config.sched_policy = SchedPolicy::Spatial;
    shared.policy_id.store(SchedPolicy::Spatial.shared_id(), Ordering::Relaxed);
    assert!(SchedulerClient::shared_manager_ready(shared, &config, || now));
    shared.manager_global_idx.store(0, Ordering::Release);
    assert!(!SchedulerClient::shared_manager_ready(shared, &config, || now));
    config.sched_policy = SchedPolicy::Overdraft;
    shared.policy_id.store(SchedPolicy::Overdraft.shared_id(), Ordering::Relaxed);
    assert!(!SchedulerClient::shared_manager_ready(shared, &config, || now));
    shared.overdraft_limit.store(config.overdraft.limit, Ordering::Release);
    assert!(SchedulerClient::shared_manager_ready(shared, &config, || now));
}

#[test]
fn startup_waits_for_republication_instead_of_using_a_stale_quota() {
    let base = std::env::temp_dir().join(format!("vnpu-startup-{}", std::process::id()));
    let local = base.with_extension("local");
    let global = base.with_extension("global");
    let path = format!("{}.device-0", local.display());
    let shared = shmem::setup::open_or_create_local(&path).unwrap();
    shared.memory_limit.store(8 * 1024 * 1024, Ordering::Relaxed);
    shared.initialized.store(1, Ordering::Release);
    unsafe {
        std::env::set_var("NPU_LOCAL_SHM_PATH", &local);
        std::env::set_var("NPU_GLOBAL_SHM_PATH", &global);
        std::env::set_var("NPU_MEMORY_LIMIT_MB", "1");
        std::env::set_var("NPU_COMPUTE_LIMIT", "50");
        std::env::set_var("NPU_SCHED_POLICY", "dynamic");
    }
    let (tx, rx) = mpsc::channel();
    let thread = thread::spawn(move || {
        let c = SchedulerClient::for_device(0);
        tx.send((c.get_hbm_quota(), c.check_memory_quota(2 * 1024 * 1024))).unwrap();
    });
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err(), "accepted manager-less stale SHM");
    shared.initialized.swap(0, Ordering::AcqRel);
    shared.memory_limit.store(1024 * 1024, Ordering::Relaxed);
    shared.compute_limit.store(50, Ordering::Relaxed);
    shared.policy_id.store(SchedPolicy::Dynamic.shared_id(), Ordering::Relaxed);
    shared.manager_pid.store(std::process::id() as i32, Ordering::Relaxed);
    shared.manager_generation.store(1, Ordering::Relaxed);
    shared.manager_global_idx.store(0, Ordering::Relaxed);
    shared.manager_heartbeat.store(monotonic_time_us(), Ordering::Relaxed);
    shared.initialized.store(1, Ordering::Release);
    assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), (1024 * 1024, RT_ERROR_MEMORY_ALLOCATION));
    thread.join().unwrap();
    std::fs::remove_file(path).unwrap();
}

#[test]
fn dead_worker_claim_before_report_publication_is_reusable() {
    let c = client(1, false);
    let shared = c.inner.shmem;
    let slot = &shared.reports[0];
    slot.pid.store(i32::MAX, Ordering::Release);
    slot.occupied.store(0, Ordering::Release);
    assert_eq!(SchedulerClient::register_worker_slot(shared, std::process::id() as i32), 0);
    assert_eq!(slot.pid.load(Ordering::Acquire), std::process::id() as i32);
    assert_eq!(slot.occupied.load(Ordering::Acquire), 1);
}

#[test]
fn stale_free_slot_observation_cannot_erase_a_preserved_report() {
    use crate::token_observer as observed;
    let c = client(1, false);
    let shared = c.inner.shmem;
    let slot = &shared.reports[0];
    let pid = std::process::id() as i32;
    slot.occupied.store(0, Ordering::Relaxed);
    slot.pid.store(0, Ordering::Release);
    observed::BARRIERS.set((Barrier::new(2), Barrier::new(2))).unwrap();
    observed::PAUSE.store(true, Ordering::Release);
    let delayed = thread::spawn(move || SchedulerClient::register_worker_slot(shared, pid));
    let (reached, resume) = observed::BARRIERS.get().unwrap();
    reached.wait();

    assert_eq!(SchedulerClient::register_worker_slot(shared, pid), 0);
    shared.state.store(STATE_MEASURING, Ordering::Release);
    slot.duration_us.store(2500, Ordering::Relaxed);
    shared.admitted_tokens[0].store(1, Ordering::Relaxed);
    slot.batch_id.store(42, Ordering::Release);
    c.retire_context(DEFAULT_CONTEXT);
    assert_eq!(slot.pid.load(Ordering::Acquire), 0);
    assert_eq!(slot.occupied.load(Ordering::Acquire), 2);
    resume.wait();
    assert_eq!(delayed.join().unwrap(), 1);

    assert_eq!(slot.pid.load(Ordering::Acquire), 0);
    assert_eq!(slot.occupied.load(Ordering::Acquire), 2);
    assert_eq!(slot.batch_id.load(Ordering::Acquire), 42);
    assert_eq!(slot.duration_us.load(Ordering::Acquire), 2500);
    assert_eq!(shared.admitted_tokens[0].load(Ordering::Acquire), 1);
}

#[test]
fn fork_child_cannot_retire_a_parent_launch() {
    let mut c = client(1, true);
    let path = std::env::temp_dir().join(format!("vnpu-fork-launch-{}", std::process::id()));
    let shared = shmem::setup::open_or_create_local(path.to_str().unwrap()).unwrap();
    std::fs::remove_file(path).unwrap();
    Arc::get_mut(&mut c.inner).unwrap().shmem = shared;
    shared.initialized.store(1, Ordering::Release);
    shared.manager_generation.store(1, Ordering::Release);
    shared.manager_heartbeat.store(monotonic_time_us(), Ordering::Release);
    start_batch(&c, 42, 1);
    let ticket = c.wait_for_token(6);
    let child = unsafe { libc::fork() };
    assert!(child >= 0);
    if child == 0 {
        ticket.complete(true);
        unsafe { libc::_exit(0) }
    }
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
    assert_eq!(status, 0);
    assert_eq!(shared.procs[0].pending_launches.load(Ordering::Acquire), 1);
    ticket.complete(true);
    assert!(!shared.has_pending_launches());
}

#[test]
fn fork_return_cannot_refund_the_parents_shared_ledger() {
    let mut client = client(0, false);
    let path = std::env::temp_dir().join(format!("vnpu-fork-completion-{}", std::process::id()));
    let shared = shmem::setup::open_or_create_local(path.to_str().unwrap()).unwrap();
    std::fs::remove_file(path).unwrap();
    Arc::get_mut(&mut client.inner).unwrap().shmem = shared;
    shared.memory_limit.store(100, Ordering::Relaxed);
    assert_eq!(client.check_memory_quota(30), RT_ERROR_NONE);
    client.post_alloc_hbm(42, 30, RT_ERROR_NONE);
    let ticket = client.claim_hbm_free(42, AllocationKind::Virtual).unwrap();
    assert_eq!(client.check_memory_quota(20), RT_ERROR_NONE);
    let child = unsafe { libc::fork() };
    assert!(child >= 0);
    if child == 0 {
        ticket.finish(RT_ERROR_NONE);
        client.post_alloc_hbm(0, 20, RT_ERROR_MEMORY_ALLOCATION);
        unsafe { libc::_exit(0) }
    }
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
    assert_eq!(status, 0);
    assert_eq!(shared.procs[0].hbm_used[0].load(Ordering::Acquire), 50);
    ticket.finish(RT_ERROR_NONE);
    client.post_alloc_hbm(0, 20, RT_ERROR_MEMORY_ALLOCATION);
    assert_eq!(shared.procs[0].hbm_used[0].load(Ordering::Acquire), 0);
}

#[test]
fn admission_without_a_replacement_manager_exits_instead_of_hanging() {
    const CHILD: &str = "HAMI_TEST_NO_MANAGER_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let c = client(0, false);
        c.inner.shmem.state.store(STATE_IDLE, Ordering::Release);
        c.inner.shmem.initialized.store(0, Ordering::Release);
        submit(&c, 6);
        panic!("unmanaged device admitted a launch");
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "worker::audit::admission_without_a_replacement_manager_exits_instead_of_hanging", "--nocapture"])
        .env(CHILD, "1")
        .output().unwrap();
    assert_eq!(output.status.code(), Some(78));
    assert!(String::from_utf8_lossy(&output.stderr).contains("did not recover during compute admission"));
}

#[test]
fn stale_manager_cannot_authorize_normal_or_overdraft_launches() {
    let c = client(3, true);
    let shared = c.inner.shmem;
    shared.manager_heartbeat.store(0, Ordering::Release);
    assert!(c.try_consume_one_token(42).is_none());
    assert_eq!(remaining(&c), 3, "an already expired lease must not spend a ticket");
    shared.state.store(STATE_IDLE, Ordering::Release);
    shared.overdraft_limit.store(10, Ordering::Release);
    let round = shared.overdraft_pool.begin_round().unwrap();
    assert!(shared.overdraft_pool.open_idle(round));
    let snapshot = shared.overdraft_pool.snapshot();
    assert!(!c.try_idle_overdraft(true));
    assert_eq!(snapshot, shared.overdraft_pool.snapshot());
    shared.manager_heartbeat.store(monotonic_time_us(), Ordering::Release);
    assert!(c.try_idle_overdraft(true));
}

#[test]
fn expired_lease_between_precheck_and_overdraft_debit_denies_launch() {
    use crate::token_observer as observed;
    let c = client(0, false);
    let shared = c.inner.shmem;
    shared.state.store(STATE_IDLE, Ordering::Release);
    shared.overdraft_limit.store(10, Ordering::Release);
    let round = shared.overdraft_pool.begin_round().unwrap();
    assert!(shared.overdraft_pool.open_idle(round));
    let snapshot = shared.overdraft_pool.snapshot();

    observed::BARRIERS.set((Barrier::new(2), Barrier::new(2))).unwrap();
    observed::PAUSE.store(true, Ordering::Release);
    let delayed = {
        let c = c.clone();
        thread::spawn(move || c.try_idle_overdraft(true))
    };
    let (reached, resume) = observed::BARRIERS.get().unwrap();
    reached.wait();
    shared.manager_heartbeat.store(0, Ordering::Release);
    resume.wait();

    assert!(!delayed.join().unwrap(), "an expired lease authorized an overdraft launch");
    assert_ne!(snapshot, shared.overdraft_pool.snapshot(), "the rejected debit must not be refunded");
    shared.manager_heartbeat.store(monotonic_time_us(), Ordering::Release);
    assert!(c.try_idle_overdraft(false));
}

#[test]
fn measurement_waits_until_admitted_native_submission_returns() {
    let c = client(1, false);
    let shared = c.inner.shmem;
    // Drive the same collector pass explicitly instead of relying on thread scheduling.
    let _collector = c.pause_measurement();
    let native_call = c.wait_for_token(6);
    let timing = timing(&c);
    clear_calls();
    close_batch(&c);
    let _ = c.poll_context(DEFAULT_CONTEXT, &timing);
    assert_eq!(shared.measurement_started_us[0].load(Ordering::Acquire), 0);
    assert_eq!(shared.reports[0].batch_id.load(Ordering::Acquire), 0);
    assert!(calls().is_empty(), "measurement overtook an admitted launch");

    native_call.complete(true);
    wait_until(|| {
        let _ = c.poll_context(DEFAULT_CONTEXT, &timing);
        shared.reports[0].batch_id.load(Ordering::Acquire) == 42
    });
    assert!(calls().iter().any(|call| matches!(call, Call::Record(_, 6))));
}

#[test]
fn contexts_on_one_card_have_independent_timing_resources_and_report_slots() {
    let c = client(4, false);
    crate::externed_api::set_context(101);
    submit(&c, 1001);
    let first = c.context_timing(101);
    crate::externed_api::set_context(202);
    submit(&c, 2002);
    let second = c.context_timing(202);
    assert_ne!(first.my_slot_idx, second.my_slot_idx);
    assert_ne!(first.start_event.load(Ordering::Relaxed), second.start_event.load(Ordering::Relaxed));
    assert_eq!(c.inner.shmem.active_workers.load(Ordering::Acquire), 2);
    assert_eq!(remaining(&c), 2);
    assert!(calls().contains(&Call::EventCreate(101)));
    assert!(calls().contains(&Call::EventCreate(202)));
    clear_calls();
    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 2);
    for timing in [&first, &second] {
        assert_eq!(c.inner.shmem.reports[timing.my_slot_idx].batch_id.load(Ordering::Acquire), 42);
        assert_eq!(c.inner.shmem.reports[timing.my_slot_idx].duration_us.load(Ordering::Acquire), 2500);
    }
    for stream in [1001, 2002] {
        assert!(calls().iter().any(|call| matches!(call, Call::Record(_, target) if *target == stream)));
    }
    assert_no_device_wait();
}

#[test]
fn retirement_releases_timing_without_losing_card_allocation_ownership() {
    let c = client(4, false);
    c.inner.shmem.memory_limit.store(100, Ordering::Release);
    c.inner.shmem.procs[0].pid.store(std::process::id() as i32, Ordering::Release);
    c.inner.shmem.procs[0].is_active.store(1, Ordering::Release);
    assert_eq!(0, c.check_memory_quota(80));
    c.post_alloc_hbm(777, 80, RT_ERROR_NONE);
    crate::externed_api::set_context(101);
    submit(&c, 1001);
    let original = c.context_timing(101);
    let old_start = original.start_event.load(Ordering::Relaxed);
    clear_calls();
    c.retire_context(101);
    assert!(calls().is_empty(), "destroyed contexts must not receive runtime calls");
    assert!(original.retired.load(Ordering::Acquire));
    assert_eq!(0, c.inner.shmem.active_workers.load(Ordering::Acquire));
    assert!(c.owns_hbm_handle(777));
    assert_eq!(80, c.inner.shmem.memory_used.load(Ordering::Acquire));
    assert_eq!(80, c.inner.shmem.procs[0].hbm_used[0].load(Ordering::Acquire));
    submit(&c, 1002); // CANN reused the context handle for a new context.
    let fresh = c.context_timing(101);
    assert!(!Arc::ptr_eq(&fresh, &original));
    assert_ne!(old_start, fresh.start_event.load(Ordering::Relaxed));
    c.post_free_hbm(777, RT_ERROR_NONE);
    assert_eq!(0, c.inner.shmem.memory_used.load(Ordering::Acquire));
}

#[test]
fn retired_completed_report_survives_until_its_round_is_consumed() {
    let c = client(4, false);
    crate::externed_api::set_context(101);
    submit(&c, 1001);
    let original = c.context_timing(101);
    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    let old_slot = original.my_slot_idx;
    c.retire_context(101);
    assert_eq!(2, c.inner.shmem.reports[old_slot].occupied.load(Ordering::Acquire));
    assert_eq!(42, c.inner.shmem.reports[old_slot].batch_id.load(Ordering::Acquire));
    let replacement = c.context_timing(101);
    assert_ne!(old_slot, replacement.my_slot_idx, "current round report must not be overwritten");
    c.inner.shmem.batch_id.store(43, Ordering::Release);
    crate::externed_api::set_context(303);
    let next = c.context_timing(303);
    assert_eq!(old_slot, next.my_slot_idx, "retired slots are reusable in the next round");
}


#[test]
fn physical_allocation_hook_charges_target_card_while_current_card_is_unchanged() {
    let current = client(4, false);
    let target = client(4, false);
    for (client, limit) in [(&current, 64), (&target, 100)] {
        client.inner.shmem.memory_limit.store(limit, Ordering::Release);
        client.inner.shmem.procs[0].pid.store(std::process::id() as i32, Ordering::Release);
        client.inner.shmem.procs[0].is_active.store(1, Ordering::Release);
    }
    crate::CLIENT.set(current.clone()).unwrap();
    crate::DEVICE_ONE.set(target.clone()).unwrap();
    crate::NATIVE_MEMORY.store(true, Ordering::Release);
    // Runtime rtDrvMemProp_t starts with side/devid, not ACL's location structure.
    #[repr(C)]
    struct RuntimePhysicalProp { side: u32, devid: u32, module: u32, page: u32, memory: u32, reserve: u64 }
    let mut prop = RuntimePhysicalProp { side: 1, devid: 1, module: 33, page: 1, memory: 0, reserve: 0 };
    let mut handle = 0u64;
    let result = crate::actual_hook::rtMallocPhysical(
        (&mut handle as *mut u64) as u64, 80, (&mut prop as *mut RuntimePhysicalProp) as u64, 0);
    assert_eq!(0, result, "target card has room although current card cannot fit 80 bytes");
    assert_ne!(0, handle);
    assert_eq!(0, current.inner.shmem.memory_used.load(Ordering::Acquire));
    assert_eq!(80, target.inner.shmem.memory_used.load(Ordering::Acquire));
    assert!(target.owns_hbm_handle_kind(handle, AllocationKind::Physical));
    assert!(!target.owns_hbm_handle(handle));
    let mut denied = 0u64;
    assert_eq!(RT_ERROR_MEMORY_ALLOCATION, crate::actual_hook::rtMallocPhysical(
        (&mut denied as *mut u64) as u64, 21, (&mut prop as *mut RuntimePhysicalProp) as u64, 0));
    assert_eq!(0, denied);
    assert_eq!(0, crate::actual_hook::rtFreePhysical(handle));
    assert_eq!(0, target.inner.shmem.memory_used.load(Ordering::Acquire));
    assert_eq!(0, current.inner.shmem.memory_used.load(Ordering::Acquire));
    assert!(calls().iter().all(|call| !matches!(call, Call::DeviceSync)));
}

include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/memory_hooks.rs"));
include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/runtime_memory_extra.rs"));
include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/runtime_memory_physical.rs"));

#[test]
fn physical_allocation_invalid_target_preserves_native_error_without_charging() {
    let current = client(4, false);
    current.inner.shmem.memory_limit.store(64, Ordering::Release);
    current.inner.shmem.procs[0].pid.store(std::process::id() as i32, Ordering::Release);
    current.inner.shmem.procs[0].is_active.store(1, Ordering::Release);
    crate::CLIENT.set(current.clone()).unwrap();
    assert!(crate::NATIVE_OVERRIDE.set(|name, _args| {
        (name == "rtMallocPhysical").then_some(107001)
    }).is_ok());
    #[repr(C)]
    struct Prop { side: u32, device: u32 }
    for device in [2, i32::MAX as u32, u32::MAX] {
        let prop = Prop { side: 1, device };
        let mut output = 0xfeed_u64;
        clear_calls();
        assert_eq!(107001, crate::actual_hook::rtMallocPhysical(
            &mut output as *mut u64 as u64, 17, &prop as *const Prop as u64, 0));
        assert_eq!(output, 0xfeed);
        assert_eq!(0, current.inner.shmem.memory_used.load(Ordering::Acquire));
        assert_eq!(calls().iter().filter(|c| matches!(c, Call::Native("rtMallocPhysical", _, _))).count(), 1);
    }
}

#[test]
fn measurement_entry_precedes_delayed_event_completion() {
    let c = client(1, false);
    submit(&c, 6);
    crate::externed_api::hold_stream(6);
    close_batch(&c);
    wait_until(|| calls().iter().any(|call| matches!(call, Call::Query(_))));
    let entry = c.inner.shmem.measurement_started_us[0].load(Ordering::Acquire);
    assert!(entry > 0);
    assert_eq!(c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire), 0);
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);

    crate::externed_api::complete_stream(6);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(c.inner.shmem.measurement_started_us[0].load(Ordering::Acquire), entry);
    assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 2500);
    assert_no_device_wait();
}

#[test]
fn measuring_waits_for_the_native_call_to_return_before_recording_its_tail() {
    let c = client(1, false);
    let ticket = c.wait_for_token(6);
    clear_calls();
    close_batch(&c);
    let (rx, thread) = waiting_thread(c.clone(), 7);
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
    assert!(calls().iter().all(|call| !matches!(call, Call::Record(_, _))));
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
    ticket.complete(true);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert!(calls().iter().any(|call| matches!(call, Call::Record(_, 6))));
    start_batch(&c, 43, 1);
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    thread.join().unwrap();
}

#[test]
fn failed_native_call_never_records_a_tail_for_its_stream() {
    let c = client(2, false);
    submit(&c, 6);
    c.wait_for_token(7).complete(false);
    clear_calls();
    close_batch(&c);
    let (rx, thread) = waiting_thread(c.clone(), 7);
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
    assert!(calls().iter().all(|call| !matches!(call, Call::Record(_, 7))));
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
    assert_no_device_wait();
    start_batch(&c, 43, 1);
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    thread.join().unwrap();
}

#[test]
fn destroyed_stream_never_receives_a_tail_or_a_completion_report() {
    let c = client(2, false);
    submit(&c, 6);
    submit(&c, 7);
    {
        let _paused = c.pause_measurement();
        c.retire_stream(StreamIdentity::new(7, 0));
    }
    clear_calls();
    close_batch(&c);
    wait_until(|| c.inner.shmem.measurement_started_us[0].load(Ordering::Acquire) != 0);
    let context = timing(&c);
    wait_until(|| matches!(context.lock.read().unwrap().measurement, Measurement::Available));
    assert!(calls().iter().all(|call| !matches!(call, Call::Record(_, 7))));
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
    assert_no_device_wait();
}

#[test]
fn late_stream_retirement_preserves_the_replacement_update_and_batch() {
    let c = client(2, false);
    let original = StreamIdentity::new(6, 1);
    let replacement = StreamIdentity::new(6, 2);
    assert_eq!(c.graph_task_update(|| original, true, || 0), 0);
    c.wait_for_stream_token(|| replacement).complete(true);
    assert_eq!(remaining(&c), 1);
    assert_eq!(c.graph_task_update(|| replacement, true, || 0), 0);

    {
        let _paused = c.pause_measurement();
        c.retire_stream(original);
    }
    c.wait_for_stream_token(|| replacement).complete(true);
    assert_eq!(remaining(&c), 1, "replacement task updates must still bypass admission");
    assert_eq!(c.graph_task_update(|| replacement, false, || 0), 0);
    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 2500);
    assert_no_device_wait();
}

#[test]
fn default_stream_alias_shares_outstanding_submissions() {
    use crate::externed_api::{CAPTURE_STATUS, current_default_stream};
    let c = client(1, false);
    let default_handle = unsafe { current_default_stream() }.unwrap();
    CAPTURE_STATUS.store(1, Ordering::Release);
    let delayed = c.wait_for_stream_token(|| crate::ownership::stream_identity(0));
    CAPTURE_STATUS.store(0, Ordering::Release);

    start_batch(&c, 43, 1);
    let current = c.wait_for_stream_token(|| crate::ownership::stream_identity(default_handle));
    delayed.complete(true);
    current.complete(true);
    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    let slot = &c.inner.shmem.reports[0];
    assert_eq!(slot.batch_id.load(Ordering::Acquire), 43);
    assert_eq!(slot.duration_us.load(Ordering::Acquire), 0);
}

#[test]
fn timing_report_uses_the_device_start_after_queued_work() {
    use crate::externed_api::{ELAPSED_BITS, set_event_timestamp};
    let c = client(1, false);
    ELAPSED_BITS.store(2.0f32.to_bits(), Ordering::Relaxed);
    submit(&c, 6);
    let slot = &c.inner.shmem.reports[0];
    slot.cpu_start_us.store(1000, Ordering::Relaxed);
    set_event_timestamp(timing(&c).start_event.load(Ordering::Relaxed), 4000);
    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(slot.cpu_start_us.load(Ordering::Acquire), shmem::REPORT_DEVICE_CLOCK | 4000);
    assert_eq!(slot.duration_us.load(Ordering::Acquire), 2000);
}

#[test]
fn inconsistent_device_timestamp_units_only_report_elapsed_time() {
    use crate::externed_api::set_event_timestamp;
    let c = client(1, false);
    submit(&c, 6);
    set_event_timestamp(timing(&c).start_event.load(Ordering::Relaxed), 4000);
    set_event_timestamp(100, 600_000);
    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    let slot = &c.inner.shmem.reports[0];
    assert_eq!(slot.cpu_start_us.load(Ordering::Acquire), shmem::REPORT_ELAPSED_ONLY);
    assert_eq!(slot.duration_us.load(Ordering::Acquire), 2500);
}

#[test]
fn start_event_creation_retries_in_the_next_batch() {
    let c = client(1, false);
    crate::externed_api::set_context(101);
    crate::externed_api::FAIL_NEXT_EVENT_CREATE.store(true, Ordering::Relaxed);
    submit(&c, 6);
    let timing = c.context_timing(101);
    let slot = &c.inner.shmem.reports[timing.my_slot_idx];
    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(slot.duration_us.load(Ordering::Acquire), 0);

    start_batch(&c, 43, 1);
    submit(&c, 6);
    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(slot.batch_id.load(Ordering::Acquire), 43);
    assert_eq!(slot.duration_us.load(Ordering::Acquire), 2500);
}

#[test]
fn graph_task_update_blocks_measurement_and_bypasses_admission_across_threads() {
    use crate::actual_hook::{
        rtKernelLaunchWithHandleV2, rtModelExecute, rtsStreamBeginTaskUpdate, rtsStreamEndTaskUpdate,
    };
    static FAIL_END_UPDATE: AtomicBool = AtomicBool::new(false);
    let c = client(2, false);
    crate::CLIENT.set(c.clone()).unwrap();
    assert!(crate::NATIVE_OVERRIDE.set(|name, args| match name {
        "rtsStreamBeginTaskUpdate" => {
            crate::externed_api::begin_task_update(args[0]);
            Some(0)
        }
        "rtsStreamEndTaskUpdate" => {
            if FAIL_END_UPDATE.load(Ordering::Acquire) {
                return Some(107001);
            }
            crate::externed_api::end_task_update(args[0]);
            Some(0)
        }
        "rtKernelLaunchWithHandleV2" | "rtModelExecute" => Some(0),
        _ => None,
    }).is_ok());

    submit(&c, 6);
    clear_calls();
    assert_eq!(unsafe { rtsStreamBeginTaskUpdate(6 as _, 0xabcd as _) }, 0);
    let result = thread::spawn(|| rtKernelLaunchWithHandleV2(0, 0, 0, 0, 0, 6, 0)).join().unwrap();
    assert_eq!(result, 0);
    assert_eq!(remaining(&c), 1);
    assert!(calls().iter().any(|call| matches!(call, Call::Native("rtKernelLaunchWithHandleV2", _, 1))));

    close_batch(&c);
    wait_until(|| c.inner.shmem.measurement_started_us[0].load(Ordering::Acquire) != 0);
    let context = timing(&c);
    wait_until(|| matches!(context.lock.read().unwrap().measurement, Measurement::Available));
    assert!(calls().iter().all(|call| !matches!(call, Call::Record(_, 6))));
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);

    FAIL_END_UPDATE.store(true, Ordering::Release);
    assert_eq!(unsafe { rtsStreamEndTaskUpdate(6 as _) }, 107001);
    start_batch(&c, 43, 1);
    assert_eq!(rtKernelLaunchWithHandleV2(0, 0, 0, 0, 0, 6, 0), 0);
    assert_eq!(remaining(&c), 0);
    close_batch(&c);
    wait_until(|| c.inner.shmem.measurement_started_us[0].load(Ordering::Acquire) != 0);
    wait_until(|| matches!(context.lock.read().unwrap().measurement, Measurement::Available));
    assert!(calls().iter().all(|call| !matches!(call, Call::Record(_, 6))));
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);

    FAIL_END_UPDATE.store(false, Ordering::Release);
    assert_eq!(unsafe { rtsStreamEndTaskUpdate(6 as _) }, 0);
    start_batch(&c, 44, 1);
    assert_eq!(rtModelExecute(0, 6, 0), 0);
    assert_eq!(remaining(&c), 0);
    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire), 44);
    assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 2500);
    assert_no_device_wait();
}

#[test]
fn graph_update_rechecks_waiter_even_when_wake_precedes_futex() {
    use crate::wait_observer as observed;

    let c = client(0, false);
    c.inner.shmem.state.store(STATE_IDLE, Ordering::Release);
    let (reached, resume) = observed::pause_first_wait();
    let (updated, updated_thread) = waiting_thread(c.clone(), 6);
    reached
        .recv_timeout(Duration::from_secs(2))
        .expect("stream 6 did not reach the futex wait");
    let (unrelated, unrelated_thread) = waiting_thread(c.clone(), 7);

    assert_eq!(c.graph_task_update(|| StreamIdentity::new(6, 0), true, || 0), 0);
    resume
        .send(())
        .expect("stream 6 stopped waiting before the Graph update");
    updated.recv_timeout(Duration::from_secs(2)).expect("Graph update must let stream 6 bypass a missed wake");
    updated_thread.join().unwrap();
    assert!(unrelated.try_recv().is_err(), "stream 7 still needs admission");
    assert_eq!(c.inner.shmem.state.load(Ordering::Acquire), STATE_IDLE);
    assert_eq!(remaining(&c), 0);
    assert_eq!(c.inner.shmem.active_workers.load(Ordering::Acquire), 0);

    start_batch(&c, 43, 2);
    unrelated.recv_timeout(Duration::from_secs(2)).unwrap();
    unrelated_thread.join().unwrap();
    assert_eq!(remaining(&c), 1);
    submit(&c, 6);
    assert_eq!(remaining(&c), 1, "an active Graph update must not consume a batch token");
    assert_no_device_wait();
}

#[test]
fn measurement_entry_is_reset_for_new_batches_and_preserved_only_with_completed_reports() {
    let c = client(2, false);
    c.inner.shmem.measurement_started_us[0].store(123, Ordering::Release);
    submit(&c, 6);
    assert_eq!(c.inner.shmem.measurement_started_us[0].load(Ordering::Acquire), 0);
    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    let entry = c.inner.shmem.measurement_started_us[0].load(Ordering::Acquire);
    assert!(entry > 0);
    c.retire_context(DEFAULT_CONTEXT);
    assert_eq!(c.inner.shmem.reports[0].occupied.load(Ordering::Acquire), 2);
    assert_eq!(c.inner.shmem.measurement_started_us[0].load(Ordering::Acquire), entry);
    c.inner.shmem.batch_id.store(43, Ordering::Release);
    let next = c.context_timing(1);
    assert_eq!(next.my_slot_idx, 0);
    assert_eq!(c.inner.shmem.measurement_started_us[0].load(Ordering::Acquire), 0);
    c.inner.shmem.measurement_started_us[0].store(456, Ordering::Release);
    c.retire_context(1); // No completed report belongs to the new context.
    assert_eq!(c.inner.shmem.measurement_started_us[0].load(Ordering::Acquire), 0);
}

#[test]
fn accepted_launch_count_includes_fast_and_stream_switch_paths() {
    let c = client(4, false);
    submit(&c, 6);
    submit(&c, 6);
    submit(&c, 7);
    submit(&c, 7);
    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire), 42);
    assert_eq!(c.inner.shmem.admitted_tokens[0].load(Ordering::Relaxed), 4);

    start_batch(&c, 43, 1);
    submit(&c, 7);
    close_batch(&c);
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    assert_eq!(c.inner.shmem.admitted_tokens[0].load(Ordering::Relaxed), 1);
}

#[test]
fn retired_ticket_does_not_enter_completed_report() {
    use crate::token_observer as observed;
    let c = client(5, false);
    submit(&c, 6);
    observed::BARRIERS.set((Barrier::new(5), Barrier::new(5))).unwrap();
    observed::PAUSE_COUNT.store(4, Ordering::Release);
    observed::AFTER_CAS.store(true, Ordering::Release);
    let workers: Vec<_> = (0..4).map(|_| waiting_thread(c.clone(), 6)).collect();
    let (reached, resume) = observed::BARRIERS.get().unwrap();
    reached.wait();
    assert_eq!(remaining(&c), 0); // five debits, four pending post-checks
    c.inner.shmem.tokens_remaining.close();
    c.inner.shmem.state.store(STATE_MEASURING, Ordering::Release);
    resume.wait();
    wait_until(|| c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire) == 42);
    assert_eq!(c.inner.shmem.admitted_tokens[0].load(Ordering::Relaxed), 1);
    for (rx, _) in &workers { assert!(rx.try_recv().is_err()); }
    c.inner.shmem.batch_id.store(43, Ordering::Relaxed);
    c.inner.shmem.active_workers.store(0, Ordering::Relaxed);
    assert!(c.inner.shmem.tokens_remaining.open(43, 4));
    c.inner.shmem.state.store(STATE_RUNNING, Ordering::Release);
    crate::raw_futex::wake_all(&c.inner.shmem.state);
    for (rx, worker) in workers {
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.join().unwrap();
    }
    assert_eq!(timing(&c).lock.read().unwrap().admitted_tokens.load(Ordering::Relaxed), 4);
}
