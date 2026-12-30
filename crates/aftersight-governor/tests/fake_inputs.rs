//! Testing prompt 14 (items 1 to 5): the governor driven by fake power,
//! thermal, and latency inputs. Item 2's model switch is in
//! `aftersight-audio` (`stt_tests`, `stt_real_tests`), item 6 in
//! `aftersight-daemon` (`ml_load_tests`).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aftersight_core::{GovernorReason, Metrics, SttMode, SttModelChoice, ThermalLevel};
use aftersight_governor::{
    Cost, FixedInputs, Governor, GovernorConfig, GovernorSources, MlPool, PowerSnapshot, WorkClass,
};

struct Rig {
    inputs: Arc<FixedInputs>,
    metrics: Arc<Metrics>,
    governor: Arc<Governor>,
}

fn rig(config: GovernorConfig) -> Rig {
    let inputs = Arc::new(FixedInputs::new());
    let metrics = Arc::new(Metrics::new());
    let governor = Governor::new(config, GovernorSources::fixed(&inputs), Arc::clone(&metrics));
    governor.poll_now();
    Rig { inputs, metrics, governor }
}

// ---- 1. Battery ----

#[test]
fn item1_battery_25_pauses_embeddings_within_one_poll_and_keeps_meeting_stt() {
    // "Within one poll", exactly: the first poll after the change revokes.
    let manual = rig(GovernorConfig::default());
    let embed = manual.governor.try_acquire(WorkClass::Embed, Cost::ONE).expect("embed on AC");
    manual.inputs.set_power(PowerSnapshot::battery(25));
    assert!(!embed.should_yield(), "nothing changes before a poll");
    manual.governor.poll_now();
    assert!(embed.should_yield(), "revoked by the first poll after the change");
    drop(embed);

    // And with the poller's own timer (300 ms here): measured. The bound
    // allows scheduling delay on a loaded machine; the claim is above.
    let config = GovernorConfig { poll: Duration::from_millis(300), ..GovernorConfig::default() };
    let rig = rig(config);
    let _poller = rig.governor.start().expect("poller");
    let embed = rig.governor.try_acquire(WorkClass::Embed, Cost::ONE).expect("embed on AC");
    let backfill = rig.governor.try_acquire(WorkClass::Backfill, Cost::ONE).expect("backfill");
    drop(backfill);

    let changed = Instant::now();
    rig.inputs.set_power(PowerSnapshot::battery(25));
    while !embed.should_yield() {
        assert!(changed.elapsed() < Duration::from_millis(300 + 2_000), "the poller stalled");
        std::thread::sleep(Duration::from_millis(5));
    }
    let reaction = changed.elapsed();
    drop(embed);
    eprintln!("item 1: embeddings revoked {reaction:?} after the battery fell (poll 300 ms)");

    let governor = &rig.governor;
    assert!(governor.try_acquire(WorkClass::Embed, Cost::ONE).is_none(), "embeddings paused");
    assert!(governor.try_acquire(WorkClass::Backfill, Cost::ONE).is_none(), "backfill paused");
    assert!(governor.try_acquire(WorkClass::Stt, Cost::ONE).is_none(), "no meeting: no STT");
    governor.set_meeting_active(true);
    let stt = governor.try_acquire(WorkClass::Stt, Cost::ONE).expect("meeting STT continues");
    assert!(!stt.should_yield());
    let diarize = governor.try_acquire(WorkClass::Diarize, Cost::ONE).expect("diarization too");
    drop((stt, diarize));
    let state = governor.state();
    assert_eq!(state.stt, SttMode::MeetingsOnly);
    assert!(!state.embed && !state.backfill);
    assert_eq!(state.reasons, vec![GovernorReason::BatteryLow]);
    governor.set_meeting_active(false);
}

#[test]
fn item1_hovering_around_30_does_not_flap_and_40_resumes() {
    let rig = rig(GovernorConfig::default());
    let governor = &rig.governor;
    let mut changes = governor.subscribe();
    changes.mark_unchanged();

    rig.inputs.set_power(PowerSnapshot::battery(25));
    governor.poll_now();
    assert!(changes.has_changed().expect("open"));
    changes.mark_unchanged();
    // Readings around the threshold, as a real battery reports while it
    // charges and drains: 29, 30, 31, ... 34. The decision holds.
    for percent in [29, 30, 31, 30, 29, 31, 32, 33, 34, 30, 31] {
        rig.inputs.set_power(PowerSnapshot::battery(percent));
        governor.poll_now();
        assert!(!governor.allows(WorkClass::Embed), "flapped to running at {percent}%");
        assert!(!governor.allows(WorkClass::Backfill), "flapped at {percent}%");
    }
    // Battery percent changes are announced (machine state), but the decision
    // never changed: every announced state still has embeddings paused.
    assert!(!changes.borrow_and_update().embed);

    rig.inputs.set_power(PowerSnapshot::battery(40));
    governor.poll_now();
    assert!(governor.allows(WorkClass::Embed) && governor.allows(WorkClass::Backfill));
    assert_eq!(governor.state().stt, SttMode::Full);
    assert!(governor.state().reasons.is_empty());
    // And on the way down again, 30 is still not "low": only under 30 is.
    rig.inputs.set_power(PowerSnapshot::battery(30));
    governor.poll_now();
    assert!(governor.allows(WorkClass::Embed));
}

// ---- 2. Thermal (decision; the model switch is tested in aftersight-audio) ----

#[test]
fn item2_thermal_critical_picks_the_smallest_model_and_recovers_after_cooling() {
    let rig = rig(GovernorConfig::default());
    let governor = &rig.governor;
    let start = Instant::now();
    rig.inputs.set_thermal(ThermalLevel::Critical);
    governor.poll_at(start, true);
    let hot = governor.state();
    assert_eq!(hot.stt_model, SttModelChoice::Smallest);
    assert_eq!(hot.stt, SttMode::Full, "STT itself continues, on the small model");
    assert!(!hot.embed && !hot.backfill);
    assert_eq!(hot.reasons, vec![GovernorReason::Thermal]);

    rig.inputs.set_thermal(ThermalLevel::Fair);
    governor.poll_at(start + Duration::from_secs(10), true);
    governor.poll_at(start + Duration::from_secs(69), true);
    assert_eq!(governor.state().stt_model, SttModelChoice::Smallest, "59 s cool is not enough");
    governor.poll_at(start + Duration::from_secs(70), true);
    let cool = governor.state();
    assert_eq!(cool.stt_model, SttModelChoice::Preferred);
    assert!(cool.embed && cool.backfill && cool.reasons.is_empty());
}

// ---- 3. Capture latency ----

#[test]
fn item3_background_work_yields_within_two_seconds_of_an_injected_breach() {
    // Default config: latency read every 1 s, budget 2.5 s.
    let rig = rig(GovernorConfig::default());
    let _poller = rig.governor.start().expect("poller");
    // A real background worker: batches of 20 ms, checking between batches.
    let stop = Arc::new(AtomicBool::new(false));
    let stopped_at = Arc::new(Mutex::new(None));
    let worker = {
        let governor = Arc::clone(&rig.governor);
        let stop = Arc::clone(&stop);
        let stopped_at = Arc::clone(&stopped_at);
        std::thread::spawn(move || {
            let permit = governor.try_acquire(WorkClass::Embed, Cost::ONE).expect("embed");
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
                if permit.should_yield() {
                    *stopped_at.lock().expect("lock") = Some(Instant::now());
                    return;
                }
            }
        })
    };
    std::thread::sleep(Duration::from_millis(1_500));
    let breach = Instant::now();
    // Injected: a frame took 4 s from trigger to persist.
    rig.metrics.record_capture_latency(4_000);
    while stopped_at.lock().expect("lock").is_none() && breach.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    stop.store(true, Ordering::SeqCst);
    worker.join().expect("join");
    let yielded = stopped_at.lock().expect("lock").expect("never yielded");
    let reaction = yielded.duration_since(breach);
    eprintln!("item 3: background work yielded {reaction:?} after the breach");
    assert!(reaction < Duration::from_secs(2), "yielded after {reaction:?}");
    let state = rig.governor.state();
    assert_eq!(state.shed_level, 1);
    assert!(state.reasons.contains(&GovernorReason::CaptureLatency));
    assert_eq!(state.stt, SttMode::Full, "STT is not shed by the first level");
}

// ---- 4. max_ml_cores = 1 ----

/// Counts jobs inside a permit and the most ever at once.
#[derive(Default)]
struct Concurrency {
    now: AtomicUsize,
    most: AtomicUsize,
    runs: AtomicUsize,
}

impl Concurrency {
    fn enter(&self) {
        let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        self.runs.fetch_add(1, Ordering::SeqCst);
    }
    fn leave(&self) {
        self.now.fetch_sub(1, Ordering::SeqCst);
    }
}

#[test]
fn item4_one_core_never_runs_two_ml_jobs_at_once() {
    let config = GovernorConfig { max_ml_cores: 1, ..GovernorConfig::default() };
    let rig = rig(config);
    let counter = Arc::new(Concurrency::default());
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut threads = Vec::new();
    // Twelve blocking workers over every CPU class, several asking for more
    // than one core.
    for index in 0..12_u32 {
        let class = [WorkClass::Stt, WorkClass::Diarize, WorkClass::Backfill, WorkClass::Embed]
            [index as usize % 4];
        let governor = Arc::clone(&rig.governor);
        let counter = Arc::clone(&counter);
        threads.push(std::thread::spawn(move || {
            while Instant::now() < deadline {
                let Some(permit) = governor.acquire_until(
                    class,
                    Cost::cores(1 + index % 3),
                    Instant::now() + Duration::from_millis(50),
                ) else {
                    continue;
                };
                counter.enter();
                std::thread::sleep(Duration::from_micros(300));
                counter.leave();
                drop(permit);
            }
        }));
    }
    // The pools too: each pool thread loops on permits.
    let mut jobs = Vec::new();
    for pool in MlPool::ALL {
        let class = match pool {
            MlPool::Stt => WorkClass::Stt,
            MlPool::Diarize => WorkClass::Diarize,
            MlPool::Embed => WorkClass::Embed,
            MlPool::Lens => WorkClass::Lens,
        };
        let governor = Arc::clone(&rig.governor);
        let counter = Arc::clone(&counter);
        jobs.push(
            rig.governor
                .spawn_on(pool, move || {
                    while Instant::now() < deadline {
                        let Some(permit) = governor.acquire_until(
                            class,
                            Cost::ONE,
                            Instant::now() + Duration::from_millis(50),
                        ) else {
                            continue;
                        };
                        counter.enter();
                        std::thread::sleep(Duration::from_micros(300));
                        counter.leave();
                        drop(permit);
                    }
                })
                .expect("spawn"),
        );
    }
    // And async acquirers.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let governor = Arc::clone(&rig.governor);
            let counter = Arc::clone(&counter);
            tasks.push(tokio::spawn(async move {
                while Instant::now() < deadline {
                    let permit = governor.acquire(WorkClass::Embed, Cost::ONE).await;
                    counter.enter();
                    tokio::time::sleep(Duration::from_micros(300)).await;
                    counter.leave();
                    drop(permit);
                }
            }));
        }
        for task in tasks {
            task.await.expect("task");
        }
    });
    for thread in threads {
        thread.join().expect("join");
    }
    for job in jobs {
        job.join();
    }
    let runs = counter.runs.load(Ordering::SeqCst);
    let most = counter.most.load(Ordering::SeqCst);
    eprintln!("item 4: {runs} ML jobs in 2 s, at most {most} at once");
    assert!(runs > 500, "only {runs} jobs ran");
    assert_eq!(most, 1);
    assert_eq!(rig.governor.state().cores_in_use, 0);
}

// ---- 5. Revocable permits ----

/// A long embedding job: `batches` of `batch` each, checking
/// `should_yield` between batches as the indexer does.
fn embedding_job(
    governor: &Arc<Governor>,
    batch: Duration,
    revoked_at: &Arc<Mutex<Option<Instant>>>,
) -> (u32, u32, Option<Instant>) {
    let permit = governor.try_acquire(WorkClass::Embed, Cost::ONE).expect("embed");
    let mut done = 0;
    let mut after_revoke = 0;
    for _ in 0..1_000 {
        std::thread::sleep(batch);
        done += 1;
        let revoked = *revoked_at.lock().expect("lock");
        if revoked.is_some_and(|at| Instant::now() > at) {
            after_revoke += 1;
        }
        if permit.should_yield() {
            return (done, after_revoke, Some(Instant::now()));
        }
    }
    (done, after_revoke, None)
}

#[test]
fn item5_a_long_embedding_batch_yields_within_one_batch_of_a_revoke() {
    let batch = Duration::from_millis(100);
    // Three ways a permit is revoked: battery, heat, and STT waiting for the
    // only core.
    for cause in ["battery", "thermal", "stt_waiting"] {
        let config = GovernorConfig { max_ml_cores: 1, ..GovernorConfig::default() };
        let rig = rig(config);
        let revoked_at = Arc::new(Mutex::new(None));
        let worker = {
            let governor = Arc::clone(&rig.governor);
            let revoked_at = Arc::clone(&revoked_at);
            std::thread::spawn(move || embedding_job(&governor, batch, &revoked_at))
        };
        std::thread::sleep(batch * 3 + batch / 2);
        let stt_waiter = match cause {
            "battery" => {
                *revoked_at.lock().expect("lock") = Some(Instant::now());
                rig.inputs.set_power(PowerSnapshot::battery(20));
                rig.governor.poll_now();
                None
            }
            "thermal" => {
                *revoked_at.lock().expect("lock") = Some(Instant::now());
                rig.inputs.set_thermal(ThermalLevel::Serious);
                rig.governor.poll_now();
                None
            }
            _ => {
                let governor = Arc::clone(&rig.governor);
                let waiting = Arc::new(AtomicU32::new(0));
                *revoked_at.lock().expect("lock") = Some(Instant::now());
                let flag = Arc::clone(&waiting);
                Some(std::thread::spawn(move || {
                    flag.store(1, Ordering::SeqCst);
                    governor
                        .acquire_until(
                            WorkClass::Stt,
                            Cost::ONE,
                            Instant::now() + Duration::from_secs(5),
                        )
                        .map(|permit| permit.class())
                }))
            }
        };
        let (done, after_revoke, yielded) = worker.join().expect("join");
        let yielded = yielded.expect("the job never yielded");
        let revoked = revoked_at.lock().expect("lock").expect("revoked");
        let lag = yielded.duration_since(revoked);
        eprintln!("item 5 ({cause}): {done} batches, {after_revoke} finished after the revoke, yielded {lag:?} after it");
        assert!(after_revoke <= 1, "{cause}: {after_revoke} batches ran after the revoke");
        assert!(lag <= batch + Duration::from_millis(50), "{cause}: yielded {lag:?} after");
        if let Some(waiter) = stt_waiter {
            assert_eq!(waiter.join().expect("join"), Some(WorkClass::Stt), "STT got the core");
        }
    }
}
