use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Barrier, mpsc};
use crate::{Call, calls, clear_calls};

fn client(tokens: u64, active: bool) -> SchedulerClient {
    let shmem = Box::leak(Box::new(unsafe { std::mem::zeroed::<LocalContainerShmem>() }));
    shmem.state.store(STATE_RUNNING, Ordering::Release);
    shmem.batch_id.store(42, Ordering::Release);
    assert!(shmem.tokens_remaining.open(42, tokens));
    shmem.active_workers.store(if active {1} else {0}, Ordering::Release);
    shmem.compute_limit.store(50, Ordering::Release);
    shmem.manager_heartbeat.store(monotonic_time_us(), Ordering::Relaxed);
    shmem.initialized.store(1, Ordering::Release);
    shmem.reports[0].cpu_start_us.store(if active {100} else {0}, Ordering::Release);
    shmem.reports[0].occupied.store(1, Ordering::Release);
    shmem.reports[0].pid.store(std::process::id() as i32, Ordering::Release);
    SchedulerClient { inner: Arc::new(SchedulerClientInner {
        owner_pid: std::process::id(),
        shmem, my_proc_idx: 0, physical_id: 0,
        contexts: Mutex::new(HashMap::from([(0, Arc::new(ContextTiming {
            my_slot_idx: 0,
            lock: RwLock::new(InnerLock { internal_stream:10, start_event:11, end_event:12,
                tracking_event:13, batch_active:active, current_batch_id:if active {42} else {0},
                last_user_stream:6, admitted_tokens:AtomicU64::new(0), measurement_valid:active }),
            retired: AtomicBool::new(false),
            in_flight_launches: AtomicU64::new(0),
        }))])),
        hbm_handle_map:Mutex::new(HashMap::new()), is_stub:false, sched_policy:SchedPolicy::Dynamic,
    }) }
}
fn timing(c: &SchedulerClient) -> Arc<ContextTiming> { c.context_timing(0) }
pub fn remaining(c: &SchedulerClient) -> u64 { c.inner.shmem.tokens_remaining.remaining() }
fn wait_until(mut predicate: impl FnMut()->bool) {
    let limit=Instant::now()+Duration::from_secs(2);
    while !predicate() { assert!(Instant::now()<limit,"bounded condition wait failed"); thread::yield_now(); }
}
fn waiting_thread(c: SchedulerClient, stream: u64) -> (mpsc::Receiver<()>, thread::JoinHandle<()>) {
    let (ready_tx, ready_rx)=mpsc::channel(); let (tx,rx)=mpsc::channel();
    let join=thread::spawn(move || { ready_tx.send(()).unwrap(); c.wait_for_token(stream); tx.send(()).unwrap(); });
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
        assert_eq!(guard.last_user_stream, 6);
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
    let context = timing(&c);
    let lock = context.lock.read().unwrap();
    assert_eq!(lock.current_batch_id, 43,
        "old admission consumed a replacement batch without reinitialization");
    assert_eq!(remaining(&c), 0);
    assert_eq!(c.inner.shmem.active_workers.load(Ordering::Acquire), 1);
    assert_eq!(calls(), vec![Call::Record(11, 10)]);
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
    for expected in (0..37).rev() { assert!(c.try_consume_one_token(42)); assert_eq!(expected,remaining(&c)); }
    for _ in 0..100 { assert!(!c.try_consume_one_token(42)); assert_eq!(0,remaining(&c)); }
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
        thread::spawn(move || { barrier.wait(); c.try_consume_one_token(42) })
    }).collect();
    barrier.wait();
    let winners = threads.into_iter().filter_map(|t| t.join().unwrap().then_some(())).count();
    assert_eq!(winners, 1);
    assert_eq!(remaining(&c), 0);
    assert!(!c.try_consume_one_token(42));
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
            if c.try_consume_one_token(42) {n.fetch_add(1,Ordering::Relaxed);}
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
        b.wait(); for _ in 0..200 {c.wait_for_token(6);}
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
    assert_eq!(42,guard.current_batch_id);assert_eq!(6,guard.last_user_stream);
    drop(guard);h.join().unwrap();
}

#[test]
fn different_stream_requires_writer_and_preserves_current_batch_events() {
    let c=client(2,true);let context=timing(&c);let guard=context.lock.read().unwrap();
    let (rx,h)=waiting_thread(c.clone(),7);
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());assert_eq!(2,remaining(&c));
    drop(guard);rx.recv_timeout(Duration::from_secs(2)).unwrap();h.join().unwrap();
    assert_eq!(1,remaining(&c));assert_eq!(7,timing(&c).lock.read().unwrap().last_user_stream);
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
    assert_eq!(1,remaining(&c));assert_eq!(vec![Call::Record(11,10)],calls());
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
    assert_eq!(vec![Call::Record(11,10)],calls());
}

#[test]
fn measuring_uses_exclusive_original_event_chain_and_exactly_one_process_report() {
    let c=client(0,true);c.inner.shmem.state.store(STATE_MEASURING,Ordering::Release);
    let context=timing(&c);let guard=context.lock.read().unwrap();let (rx,h)=waiting_thread(c.clone(),6);
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());assert!(calls().is_empty());
    assert_eq!(0,c.inner.shmem.reported_count.load(Ordering::Acquire));drop(guard);
    wait_until(||c.inner.shmem.reported_count.load(Ordering::Acquire)==1);
    assert_eq!(42,c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire));
    assert_eq!(2500,c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire));
    assert_eq!(vec![Call::Capture(6),Call::Record(13,6),Call::Wait(10,13),Call::Record(12,10),
        Call::StreamSync(10),Call::Elapsed(11,12)],calls());
    assert!(rx.try_recv().is_err());clear_calls();
    c.inner.shmem.batch_id.store(43,Ordering::Relaxed);
    c.inner.shmem.active_workers.store(0,Ordering::Relaxed);c.inner.shmem.reported_count.store(0,Ordering::Relaxed);
    assert!(c.inner.shmem.tokens_remaining.open(43, 1));
    c.inner.shmem.state.store(STATE_RUNNING,Ordering::Release);futex::wake_all(&c.inner.shmem.state);
    rx.recv_timeout(Duration::from_secs(2)).unwrap();h.join().unwrap();
    assert_eq!(0,remaining(&c));assert_eq!(vec![Call::Record(11,10)],calls());
    assert_eq!(1,c.inner.shmem.active_workers.load(Ordering::Acquire));
    assert_eq!(0,c.inner.shmem.reported_count.load(Ordering::Acquire));
}

/// Check pending-stream attribution through measurement and the next admission.
fn pending_stream_measurement(previous_stream: u64, start_running: bool) {
    use crate::wait_observer as observed;
    let c = client(0, true);
    timing(&c).lock.write().unwrap().last_user_stream = previous_stream;
    c.inner.shmem.state.store(if start_running { STATE_RUNNING } else { STATE_MEASURING }, Ordering::Release);
    let unlocks = observed::WRITE_UNLOCKS.load(Ordering::Acquire);
    let (rx, thread) = waiting_thread(c.clone(), 7);
    if start_running {
        // The request must execute the RUNNING/zero-token unlock before the
        // manager advances; merely starting the thread would not prove that.
        wait_until(|| observed::WRITE_UNLOCKS.load(Ordering::Acquire) > unlocks);
        assert!(rx.try_recv().is_err());
        c.inner.shmem.state.store(STATE_MEASURING, Ordering::Release);
    }
    wait_until(|| c.inner.shmem.reported_count.load(Ordering::Acquire) == 1);
    let trace = calls();
    let measured_stream = timing(&c).lock.read().unwrap().last_user_stream;
    let duration = c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire);
    assert_eq!(c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire), 42);
    assert!(rx.try_recv().is_err(), "measurement is not admission for stream 7");

    c.inner.shmem.batch_id.store(43, Ordering::Relaxed);
    c.inner.shmem.active_workers.store(0, Ordering::Relaxed);
    assert!(c.inner.shmem.tokens_remaining.open(43, 1));
    c.inner.shmem.state.store(STATE_RUNNING, Ordering::Release);
    futex::wake_all(&c.inner.shmem.state);
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    thread.join().unwrap();

    assert_eq!(measured_stream, previous_stream,
        "pending stream 7 replaced the stream belonging to batch 42; trace: {trace:?}");
    if previous_stream == 0 {
        assert_eq!(trace, vec![Call::DeviceSync]);
        assert_eq!(duration, 0, "default-stream drain remains an untimed completion");
    } else {
        assert_eq!(trace, vec![Call::Capture(previous_stream), Call::Record(13, previous_stream),
            Call::Wait(10, 13), Call::Record(12, 10), Call::StreamSync(10), Call::Elapsed(11, 12)]);
        assert_eq!(duration, 2500);
    }
    let context = timing(&c);
    let lock = context.lock.read().unwrap();
    assert_eq!(lock.current_batch_id, 43);
    assert_eq!(lock.last_user_stream, 7, "new stream is published after admission");
    assert_eq!(remaining(&c), 0);
    assert_eq!(c.inner.shmem.active_workers.load(Ordering::Acquire), 1);
}

#[test]
fn pending_stream_switch_measures_previous_batch_stream() {
    pending_stream_measurement(6, false);
}

#[test]
fn pending_stream_switch_preserves_default_stream_drain() {
    pending_stream_measurement(0, false);
}

#[test]
fn pending_stream_switch_waits_without_tokens_before_measuring_previous_stream() {
    pending_stream_measurement(6, true);
}

#[test]
fn pending_stream_switch_preserves_attribution_until_woken_and_admitted() {
    use crate::wait_observer as observed;
    let c = client(0, true);
    c.inner.shmem.state.store(STATE_IDLE, Ordering::Release);
    observed::REGION.set(c.inner.shmem).unwrap();
    let (rx, thread) = waiting_thread(c.clone(), 7);
    wait_until(|| observed::WAIT_CALLS.load(Ordering::Acquire) == 1);
    let pending_stream = timing(&c).lock.read().unwrap().last_user_stream;
    assert!(rx.try_recv().is_err());
    assert!(calls().is_empty());
    observed::publish_next_batch();
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    thread.join().unwrap();
    assert_eq!(pending_stream, 6, "a waiting request must not change batch attribution");
    let context = timing(&c);
    let lock = context.lock.read().unwrap();
    assert_eq!(lock.last_user_stream, 7);
    assert_eq!(lock.current_batch_id, 43);
    assert_eq!(remaining(&c), 0);
    assert_eq!(calls(), vec![Call::Record(11, 10)]);
}

#[test]
fn waiting_writer_progresses_under_continuous_same_stream_readers() {
    let c=client(1_000_000,true);let stop=Arc::new(AtomicBool::new(false));let attempts=Arc::new(AtomicU64::new(0));
    let readers:Vec<_>=(0..8).map(|_|{let c=c.clone();let stop=stop.clone();let n=attempts.clone();thread::spawn(move||{
        while !stop.load(Ordering::Acquire) {let _=c.try_same_stream_token(6);n.fetch_add(1,Ordering::Relaxed);}
    })}).collect();
    wait_until(||attempts.load(Ordering::Acquire)>1000);
    let (tx,rx)=mpsc::channel();let writer={let c=c.clone();thread::spawn(move||{
        let context=timing(&c);let mut g=context.lock.write().unwrap();g.last_user_stream=7;tx.send(()).unwrap();
    })};
    let outcome=rx.recv_timeout(Duration::from_secs(2));stop.store(true,Ordering::Release);
    for h in readers {h.join().unwrap();}writer.join().unwrap();outcome.expect("writer did not progress on tested platform");
    assert_eq!(7,timing(&c).lock.read().unwrap().last_user_stream);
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
    c.wait_for_token(6);
    assert_eq!(remaining(&c), 0, "one ticket consumed in the new batch");
    assert_eq!(timing(&c).lock.read().unwrap().current_batch_id, 43);
    assert_eq!(c.inner.shmem.active_workers.load(Ordering::Acquire), 1);
    assert_eq!(observed::WAIT_CALLS.load(Ordering::Acquire), if after_unlock { 0 } else { 1 });
    if !after_unlock { assert_eq!(observed::WAIT_ERRNO.load(Ordering::Acquire), libc::EAGAIN); }
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), if state == STATE_MEASURING { 1 } else { 0 });
    if state == STATE_MEASURING {
        assert_eq!(c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire), 42);
        assert_eq!(calls(), vec![Call::Capture(6), Call::Record(13,6), Call::Wait(10,13),
            Call::Record(12,10), Call::StreamSync(10), Call::Elapsed(11,12), Call::Record(11,10)]);
    } else { assert_eq!(calls(), vec![Call::Record(11,10)]); }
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
    assert_eq!(observed::WAIT_CALLS.load(Ordering::Acquire), 1);
    assert_eq!(calls(), vec![Call::Record(11,10)]);
}


fn untimed_completion(stream: u64, capture: u32) {
    crate::externed_api::CAPTURE_STATUS.store(capture, Ordering::Release);
    let c = client(1, true);
    let timing = c.context_timing(0);
    let mut lock = timing.lock.write().unwrap();
    lock.last_user_stream = stream;
    c.measure_and_report_batch(&timing, &mut lock);
    assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 0);
    assert_eq!(c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire), 42);
    assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 1);
    assert!(calls().contains(&Call::DeviceSync));
    assert!(!calls().iter().any(|c| matches!(c, Call::Elapsed(_, _))));
}

#[test]
fn no_stream_drains_without_reporting_request_idle_time_as_execution() { untimed_completion(0, 0); }

#[test]
fn capture_drains_without_reporting_request_idle_time_as_execution() { untimed_completion(6, 1); }

#[test]
fn failed_measurement_calls_drain_without_training_and_next_batch_recovers() {
    use crate::externed_api::FAILURE_STAGE;
    for stage in 1..=7 {
        clear_calls();
        let c = client(1, false);
        FAILURE_STAGE.store(stage, Ordering::Release);
        c.wait_for_token(6);
        if stage == 1 {
            // The failed start must stay invalid after later SDK calls recover.
            FAILURE_STAGE.store(0, Ordering::Release);
        }
        c.inner.shmem.state.store(STATE_MEASURING, Ordering::Release);
        let context = timing(&c);
        c.measure_and_report_batch(&context, &mut context.lock.write().unwrap());
        assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 0,
            "SDK failure at stage {stage} published a timing sample");
        assert!(calls().contains(&Call::DeviceSync), "stage {stage} did not drain safely");
        assert_eq!(c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire), 42);
        assert_eq!(c.inner.shmem.admitted_tokens[0].load(Ordering::Acquire), 1);

        FAILURE_STAGE.store(0, Ordering::Release);
        c.inner.shmem.batch_id.store(43, Ordering::Relaxed);
        c.inner.shmem.active_workers.store(0, Ordering::Relaxed);
        c.inner.shmem.reported_count.store(0, Ordering::Relaxed);
        assert!(c.inner.shmem.tokens_remaining.open(43, 1));
        c.inner.shmem.state.store(STATE_RUNNING, Ordering::Release);
        c.wait_for_token(6);
        c.inner.shmem.state.store(STATE_MEASURING, Ordering::Release);
        c.measure_and_report_batch(&context, &mut context.lock.write().unwrap());
        assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 2500,
            "stage {stage} poisoned a later valid batch");
    }
}

#[test]
fn accepted_stream_switch_drains_all_work_without_training_partial_sample() {
    let c = client(3, false);
    c.wait_for_token(6);
    c.wait_for_token(7);
    c.wait_for_token(6); // Switching back cannot restore single-stream validity.
    clear_calls();
    c.inner.shmem.state.store(STATE_MEASURING, Ordering::Release);
    let context = timing(&c);
    c.measure_and_report_batch(&context, &mut context.lock.write().unwrap());
    assert_eq!(calls(), vec![Call::DeviceSync]);
    assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 0);
    assert_eq!(c.inner.shmem.admitted_tokens[0].load(Ordering::Acquire), 3);
}

#[test]
fn invalid_elapsed_values_are_not_published_as_execution_time() {
    use crate::externed_api::ELAPSED_BITS;
    for value in [f32::NAN, f32::INFINITY, -1.0] {
        clear_calls();
        let c = client(1, false);
        c.wait_for_token(6);
        ELAPSED_BITS.store(value.to_bits(), Ordering::Release);
        c.inner.shmem.state.store(STATE_MEASURING, Ordering::Release);
        let context = timing(&c);
        c.measure_and_report_batch(&context, &mut context.lock.write().unwrap());
        assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 0);
        assert!(calls().contains(&Call::DeviceSync));
    }
    ELAPSED_BITS.store(2.5f32.to_bits(), Ordering::Release);
}

#[test]
fn failed_device_drain_stops_instead_of_publishing_completion() {
    const CHILD: &str = "HAMI_TEST_FAILED_DRAIN_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let c = client(1, true);
        let context = timing(&c);
        context.lock.write().unwrap().last_user_stream = 0;
        crate::externed_api::FAILURE_STAGE.store(8, Ordering::Release);
        c.measure_and_report_batch(&context, &mut context.lock.write().unwrap());
        panic!("failed device drain returned to the application");
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "worker::audit::failed_device_drain_stops_instead_of_publishing_completion", "--nocapture"])
        .env(CHILD, "1")
        .output().unwrap();
    assert_eq!(output.status.code(), Some(78), "{}", String::from_utf8_lossy(&output.stdout));
}

fn ready_manager_fixture() -> (&'static LocalContainerShmem, ManagerConfig, u64) {
    let shared = Box::leak(Box::new(unsafe { std::mem::zeroed::<LocalContainerShmem>() }));
    let config = ManagerConfig {
        global_shm_path: String::new(), local_shm_path: String::new(), physical_device_id: Some(0),
        compute_limit: 50, memory_limit_mb: 1, sched_policy: SchedPolicy::Dynamic,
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
    c.retire_context(0);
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
        c.wait_for_token(6);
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
    assert!(!c.try_consume_one_token(42));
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
    let c = client(1, true);
    let shared = c.inner.shmem;
    let native_call = c.admit_launch(6).unwrap();
    shared.state.store(STATE_MEASURING, Ordering::Release);
    let (rx, worker) = waiting_thread(c.clone(), 6);
    wait_until(|| {
        crate::wait_observer::ACTIVE_MEASURING_WAITS.load(Ordering::Acquire) != 0
            || shared.reports[0].batch_id.load(Ordering::Acquire) != 0
    });
    assert_ne!(0, crate::wait_observer::ACTIVE_MEASURING_WAITS.load(Ordering::Acquire),
        "worker did not wait for the in-flight launch");
    assert!(rx.try_recv().is_err());
    assert_eq!(0, shared.reports[0].batch_id.load(Ordering::Acquire));
    assert!(calls().is_empty(), "the tail event would overtake an admitted launch");
    drop(native_call);
    wait_until(|| shared.reports[0].batch_id.load(Ordering::Acquire) == 42);
    assert!(calls().contains(&Call::Record(13, 6)));
    crate::wait_observer::REGION.set(shared).unwrap();
    crate::wait_observer::publish_next_batch();
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    worker.join().unwrap();
}

#[test]
fn contexts_on_one_card_have_independent_timing_resources_and_report_slots() {
    let c = client(4, false);
    crate::externed_api::set_context(101);
    c.wait_for_token(1001);
    let first = c.context_timing(101);
    crate::externed_api::set_context(202);
    c.wait_for_token(2002);
    let second = c.context_timing(202);
    assert_ne!(first.my_slot_idx, second.my_slot_idx);
    let first_stream = first.lock.read().unwrap().internal_stream;
    let second_stream = second.lock.read().unwrap().internal_stream;
    assert_ne!(first_stream, second_stream);
    assert_eq!(2, c.inner.shmem.active_workers.load(Ordering::Acquire));
    assert_eq!(2, remaining(&c));
    assert_eq!(1, calls().iter().filter(|call| **call == Call::StreamCreate(101)).count());
    assert_eq!(1, calls().iter().filter(|call| **call == Call::StreamCreate(202)).count());
    clear_calls();
    crate::externed_api::set_context(101);
    c.measure_and_report_batch(&first, &mut first.lock.write().unwrap());
    crate::externed_api::set_context(202);
    c.measure_and_report_batch(&second, &mut second.lock.write().unwrap());
    assert_eq!(2, c.inner.shmem.reported_count.load(Ordering::Acquire));
    for timing in [&first, &second] {
        assert_eq!(42, c.inner.shmem.reports[timing.my_slot_idx].batch_id.load(Ordering::Acquire));
        assert_eq!(2500, c.inner.shmem.reports[timing.my_slot_idx].duration_us.load(Ordering::Acquire));
    }
    // The fake runtime rejects any event/stream whose creator context differs.
    assert!(calls().contains(&Call::StreamSync(first_stream)));
    assert!(calls().contains(&Call::StreamSync(second_stream)));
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
    c.wait_for_token(1001);
    let original = c.context_timing(101);
    let old_stream = original.lock.read().unwrap().internal_stream;
    clear_calls();
    c.retire_context(101);
    assert!(calls().is_empty(), "destroyed contexts must not receive runtime calls");
    assert!(original.retired.load(Ordering::Acquire));
    assert_eq!(0, c.inner.shmem.active_workers.load(Ordering::Acquire));
    assert!(c.owns_hbm_handle(777));
    assert_eq!(80, c.inner.shmem.memory_used.load(Ordering::Acquire));
    assert_eq!(80, c.inner.shmem.procs[0].hbm_used[0].load(Ordering::Acquire));
    c.wait_for_token(1002); // CANN reused the context handle for a new context.
    let fresh = c.context_timing(101);
    assert!(!Arc::ptr_eq(&fresh, &original));
    assert_ne!(old_stream, fresh.lock.read().unwrap().internal_stream);
    c.post_free_hbm(777, RT_ERROR_NONE);
    assert_eq!(0, c.inner.shmem.memory_used.load(Ordering::Acquire));
}

#[test]
fn retired_completed_report_survives_until_its_round_is_consumed() {
    let c = client(4, false);
    crate::externed_api::set_context(101);
    c.wait_for_token(1001);
    let original = c.context_timing(101);
    c.measure_and_report_batch(&original, &mut original.lock.write().unwrap());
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
fn measurement_entry_is_published_before_device_synchronization() {
    let c = client(1, true);
    crate::CLIENT.set(c.clone()).unwrap();
    *crate::externed_api::SYNC_OBSERVER.lock().unwrap() = Some(|| {
        let c = crate::CLIENT.get().unwrap();
        let entry = c.inner.shmem.measurement_started_us[0].load(Ordering::Acquire);
        assert!(entry > 0, "measurement entry must precede the blocking SDK call");
        assert_eq!(c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire), 0);
        assert_eq!(c.inner.shmem.reported_count.load(Ordering::Acquire), 0);
        thread::sleep(Duration::from_millis(40));
        assert_eq!(entry, c.inner.shmem.measurement_started_us[0].load(Ordering::Acquire));
    });
    let timing = timing(&c);
    c.measure_and_report_batch(&timing, &mut timing.lock.write().unwrap());
    let entry = c.inner.shmem.measurement_started_us[0].load(Ordering::Acquire);
    assert!(shmem::monotonic_time_us() - entry >= 40_000);
    assert_eq!(c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire), 42);
    assert_eq!(c.inner.shmem.reports[0].duration_us.load(Ordering::Acquire), 2500);
    *crate::externed_api::SYNC_OBSERVER.lock().unwrap() = None;
    // A later synchronization must not invoke the completed measurement's observer.
    unsafe { crate::externed_api::rtStreamSynchronize(0); }
}

#[test]
fn measurement_entry_is_reset_for_new_batches_and_preserved_only_with_completed_reports() {
    let c = client(2, false);
    c.inner.shmem.measurement_started_us[0].store(123, Ordering::Release);
    c.wait_for_token(6);
    assert_eq!(c.inner.shmem.measurement_started_us[0].load(Ordering::Acquire), 0);
    let timing = timing(&c);
    c.measure_and_report_batch(&timing, &mut timing.lock.write().unwrap());
    let entry = c.inner.shmem.measurement_started_us[0].load(Ordering::Acquire);
    assert!(entry > 0);
    c.retire_context(0);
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
    c.wait_for_token(6); // first ticket
    c.wait_for_token(6); // same-stream fast path
    c.wait_for_token(7); // stream switch
    c.wait_for_token(7);
    let context = timing(&c);
    let mut lock = context.lock.write().unwrap();
    c.inner.shmem.tokens_remaining.close();
    c.inner.shmem.state.store(STATE_MEASURING, Ordering::Release);
    c.measure_and_report_batch(&context, &mut lock);
    assert_eq!(c.inner.shmem.reports[0].batch_id.load(Ordering::Acquire), 42);
    assert_eq!(c.inner.shmem.admitted_tokens[0].load(Ordering::Relaxed), 4);
    drop(lock);
    c.inner.shmem.batch_id.store(43, Ordering::Relaxed);
    assert!(c.inner.shmem.tokens_remaining.open(43, 1));
    c.inner.shmem.state.store(STATE_RUNNING, Ordering::Release);
    c.wait_for_token(7);
    let mut lock = context.lock.write().unwrap();
    c.inner.shmem.tokens_remaining.close();
    c.inner.shmem.state.store(STATE_MEASURING, Ordering::Release);
    c.measure_and_report_batch(&context, &mut lock);
    assert_eq!(c.inner.shmem.admitted_tokens[0].load(Ordering::Relaxed), 1);
}

#[test]
fn retired_ticket_does_not_enter_completed_report() {
    use crate::token_observer as observed;
    let c = client(5, false);
    c.wait_for_token(6);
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
