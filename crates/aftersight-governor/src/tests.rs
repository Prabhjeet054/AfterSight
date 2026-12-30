//! Policy, permits, pools, and the poller.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_core::{GovernorReason, Metrics, SttMode, SttModelChoice, ThermalLevel};

use crate::{
    Cost, FixedInputs, Governor, GovernorConfig, GovernorSources, Inputs, MlPool, Policy,
    PowerSnapshot, QosClass, WorkClass,
};

fn config() -> GovernorConfig {
    GovernorConfig::default()
}

fn on(power: PowerSnapshot) -> Inputs {
    Inputs { power, thermal: ThermalLevel::Nominal, ..Inputs::default() }
}

#[test]
fn low_battery_pauses_background_and_keeps_stt_for_meetings_with_hysteresis() {
    let config = config();
    assert_eq!(config.pause_ml_on_battery_below, 30);
    let mut policy = Policy::new();
    let now = Instant::now();
    let decision = policy.decide(&config, &on(PowerSnapshot::battery(31)), now);
    assert!(decision.embed && decision.backfill);
    assert_eq!(decision.stt, SttMode::Full);

    let decision = policy.decide(&config, &on(PowerSnapshot::battery(29)), now);
    assert!(!decision.embed && !decision.backfill);
    assert_eq!(decision.stt, SttMode::MeetingsOnly);
    assert!(decision.diarize);
    assert_eq!(decision.reasons, vec![GovernorReason::BatteryLow]);
    // Hysteresis: 30..34 stays paused; 35 resumes.
    for percent in 30..35 {
        assert!(!policy.decide(&config, &on(PowerSnapshot::battery(percent)), now).embed);
    }
    assert!(policy.decide(&config, &on(PowerSnapshot::battery(35)), now).embed);
    // Plugged in resumes at any charge.
    policy.decide(&config, &on(PowerSnapshot::battery(10)), now);
    let plugged =
        PowerSnapshot { on_battery: Some(false), battery_percent: Some(10), low_power_mode: false };
    assert!(policy.decide(&config, &on(plugged), now).embed);
}

#[test]
fn low_power_mode_saves_power_like_a_low_battery() {
    let mut policy = Policy::new();
    let power = PowerSnapshot { low_power_mode: true, ..PowerSnapshot::ac() };
    let decision = policy.decide(&config(), &on(power), Instant::now());
    assert!(!decision.embed && !decision.backfill);
    assert_eq!(decision.stt, SttMode::MeetingsOnly);
    assert_eq!(decision.reasons, vec![GovernorReason::LowPowerMode]);
}

#[test]
fn heat_pauses_background_uses_the_smallest_model_and_resumes_after_a_minute_cool() {
    let config = config();
    let mut policy = Policy::new();
    let start = Instant::now();
    for level in [ThermalLevel::Serious, ThermalLevel::Critical] {
        let inputs = Inputs { thermal: level, ..on(PowerSnapshot::ac()) };
        let decision = policy.decide(&config, &inputs, start);
        assert!(!decision.embed && !decision.backfill);
        assert_eq!(decision.stt, SttMode::Full);
        assert_eq!(decision.stt_model, SttModelChoice::Smallest);
        assert_eq!(decision.reasons, vec![GovernorReason::Thermal]);
    }
    let cool = |level| Inputs { thermal: level, ..on(PowerSnapshot::ac()) };
    assert!(!policy.decide(&config, &cool(ThermalLevel::Fair), start).embed);
    assert!(
        !policy
            .decide(&config, &cool(ThermalLevel::Nominal), start + Duration::from_secs(59))
            .embed
    );
    // Hot again restarts the clock; unknown is not cooling either.
    policy.decide(&config, &cool(ThermalLevel::Serious), start + Duration::from_secs(59));
    policy.decide(&config, &cool(ThermalLevel::Fair), start + Duration::from_secs(60));
    policy.decide(&config, &cool(ThermalLevel::Unknown), start + Duration::from_secs(100));
    assert!(
        !policy.decide(&config, &cool(ThermalLevel::Fair), start + Duration::from_secs(101)).embed
    );
    let decision =
        policy.decide(&config, &cool(ThermalLevel::Fair), start + Duration::from_secs(161));
    assert!(decision.embed);
    assert_eq!(decision.stt_model, SttModelChoice::Preferred);

    // With thermal_backoff off, heat is ignored.
    let mut off = config.clone();
    off.thermal_backoff = false;
    let decision = Policy::new().decide(&off, &cool(ThermalLevel::Critical), start);
    assert!(decision.embed);
    assert_eq!(decision.stt_model, SttModelChoice::Preferred);
}

#[test]
fn capture_latency_sheds_background_first_then_steps_up_and_down() {
    let config = config();
    let mut policy = Policy::new();
    let start = Instant::now();
    let at = |secs: u64| start + Duration::from_secs(secs);
    let p95 = |ms: Option<u32>| Inputs { capture_p95_ms: ms, ..on(PowerSnapshot::ac()) };

    assert_eq!(policy.decide(&config, &p95(Some(2_500)), at(0)).shed_level, 0);
    let decision = policy.decide(&config, &p95(Some(3_000)), at(0));
    assert_eq!(decision.shed_level, 1);
    assert!(!decision.embed && !decision.backfill);
    assert_eq!(decision.stt, SttMode::Full);
    assert_eq!(decision.reasons, vec![GovernorReason::CaptureLatency]);

    assert_eq!(policy.decide(&config, &p95(Some(3_000)), at(9)).shed_level, 1);
    let decision = policy.decide(&config, &p95(Some(3_000)), at(10));
    assert_eq!(decision.shed_level, 2);
    assert_eq!(decision.stt, SttMode::MeetingsOnly);
    let decision = policy.decide(&config, &p95(Some(3_000)), at(20));
    assert_eq!(decision.shed_level, 3);
    assert_eq!(decision.stt, SttMode::Paused);
    assert!(!decision.diarize && !decision.backfill);
    assert_eq!(policy.decide(&config, &p95(Some(9_000)), at(40)).shed_level, 3);

    // Between 80% and 100% of the budget holds the level.
    assert_eq!(policy.decide(&config, &p95(Some(2_200)), at(41)).shed_level, 3);
    assert_eq!(policy.decide(&config, &p95(Some(2_200)), at(60)).shed_level, 3);
    // Calm (or no samples) steps down one level per 10 s.
    assert_eq!(policy.decide(&config, &p95(Some(1_000)), at(61)).shed_level, 3);
    assert_eq!(policy.decide(&config, &p95(None), at(71)).shed_level, 2);
    assert_eq!(policy.decide(&config, &p95(Some(1_000)), at(81)).shed_level, 1);
    let decision = policy.decide(&config, &p95(Some(1_000)), at(91));
    assert_eq!(decision.shed_level, 0);
    assert!(decision.embed && decision.reasons.is_empty());
}

#[test]
fn process_cpu_over_the_cap_sheds_background() {
    let config = config();
    assert_eq!(config.cpu_limit_percent(), 300);
    let mut policy = Policy::new();
    let inputs = Inputs { process_cpu_percent: Some(301), ..on(PowerSnapshot::ac()) };
    let decision = policy.decide(&config, &inputs, Instant::now());
    assert_eq!(decision.shed_level, 1);
    assert!(!decision.embed);
    assert_eq!(decision.reasons, vec![GovernorReason::ProcessCpu]);
    let inputs = Inputs { process_cpu_percent: Some(300), ..on(PowerSnapshot::ac()) };
    assert!(policy.decide(&config, &inputs, Instant::now()).embed);
}

struct Rig {
    inputs: Arc<FixedInputs>,
    metrics: Arc<Metrics>,
    governor: Arc<Governor>,
}

fn rig(config: GovernorConfig) -> Rig {
    let inputs = Arc::new(FixedInputs::new());
    let metrics = Arc::new(Metrics::new());
    let governor = Governor::new(config, GovernorSources::fixed(&inputs), Arc::clone(&metrics));
    Rig { inputs, metrics, governor }
}

#[test]
fn max_ml_cores_caps_concurrent_work() {
    let rig = rig(config());
    let governor = &rig.governor;
    let first = governor.try_acquire(WorkClass::Embed, Cost::ONE).expect("first");
    let second = governor.try_acquire(WorkClass::Backfill, Cost::ONE).expect("second");
    assert!(governor.try_acquire(WorkClass::Stt, Cost::ONE).is_none());
    assert_eq!(governor.state().cores_in_use, 2);
    drop(first);
    let big = governor.try_acquire(WorkClass::Stt, Cost::ONE).expect("freed");
    drop((big, second));
    // A cost above the cap is clamped so it can run alone.
    let all = governor.try_acquire(WorkClass::Stt, Cost::cores(8)).expect("clamped");
    assert_eq!(all.cores(), 2);
    assert!(governor.try_acquire(WorkClass::Embed, Cost::ONE).is_none());
    // The LLM uses no CPU pool here: one at a time, beside ML work.
    let llm = governor.try_acquire(WorkClass::Llm, Cost::ONE).expect("llm");
    assert_eq!(llm.cores(), 0);
    assert!(governor.try_acquire(WorkClass::Llm, Cost::ONE).is_none());
}

#[test]
fn waiting_stt_goes_first_and_revokes_background_work() {
    let mut config = config();
    config.max_ml_cores = 1;
    let rig = rig(config);
    let governor = Arc::clone(&rig.governor);
    let embed = governor.try_acquire(WorkClass::Embed, Cost::ONE).expect("embed");
    assert!(!embed.should_yield());
    let waiter = {
        let governor = Arc::clone(&governor);
        std::thread::spawn(move || {
            governor
                .acquire_until(WorkClass::Stt, Cost::ONE, Instant::now() + Duration::from_secs(5))
                .map(|permit| permit.class())
        })
    };
    let started = Instant::now();
    while !embed.should_yield() {
        assert!(started.elapsed() < Duration::from_secs(5), "STT never waited");
        std::thread::sleep(Duration::from_millis(5));
    }
    // Lower classes cannot take the core in between.
    drop(embed);
    assert_eq!(waiter.join().expect("join"), Some(WorkClass::Stt));
    // Nobody waits now: nothing left registered.
    let embed = governor.try_acquire(WorkClass::Embed, Cost::ONE).expect("embed again");
    assert!(!embed.should_yield());
}

#[test]
fn a_battery_threshold_revokes_within_one_poll_and_stt_needs_a_meeting() {
    let rig = rig(config());
    let governor = &rig.governor;
    governor.poll_now();
    let embed = governor.try_acquire(WorkClass::Embed, Cost::ONE).expect("embed");
    let stt = governor.try_acquire(WorkClass::Stt, Cost::ONE).expect("stt");
    rig.inputs.set_power(PowerSnapshot::battery(12));
    governor.poll_now();
    assert!(embed.should_yield(), "embeddings are revoked in the same poll");
    assert!(stt.should_yield(), "no meeting: STT stops between chunks");
    drop((embed, stt));
    assert!(governor.try_acquire(WorkClass::Embed, Cost::ONE).is_none());
    assert!(governor.try_acquire(WorkClass::Backfill, Cost::ONE).is_none());
    assert!(governor.try_acquire(WorkClass::Stt, Cost::ONE).is_none());
    governor.set_meeting_active(true);
    let stt = governor.try_acquire(WorkClass::Stt, Cost::ONE).expect("meeting STT");
    assert!(!stt.should_yield());
    assert!(governor.try_acquire(WorkClass::Diarize, Cost::ONE).is_some());
    let state = governor.state();
    assert_eq!(state.battery_percent, Some(12));
    assert_eq!(state.stt, SttMode::MeetingsOnly);
    assert_eq!(state.reasons, vec![GovernorReason::BatteryLow]);
}

#[tokio::test]
async fn async_acquire_waits_for_a_decision_and_a_dropped_wait_leaves_nothing() {
    let rig = rig(config());
    rig.inputs.set_thermal(ThermalLevel::Critical);
    rig.governor.poll_now();
    let governor = Arc::clone(&rig.governor);
    let waiting =
        tokio::spawn(async move { governor.acquire(WorkClass::Embed, Cost::ONE).await.class() });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiting.is_finished());
    // A wait given up does not hold back lower classes forever.
    let governor = Arc::clone(&rig.governor);
    let abandoned =
        tokio::spawn(async move { governor.acquire(WorkClass::Stt, Cost::cores(9)).await });
    let blocker = rig.governor.try_acquire(WorkClass::Stt, Cost::cores(2)).expect("stt");
    tokio::time::sleep(Duration::from_millis(20)).await;
    abandoned.abort();
    let _ = abandoned.await;
    drop(blocker);
    assert!(rig.governor.try_acquire(WorkClass::Diarize, Cost::ONE).is_some());

    // Cooling for a minute (synthetic clock) lets the embed waiter in.
    let start = Instant::now();
    rig.inputs.set_thermal(ThermalLevel::Nominal);
    rig.governor.poll_at(start, true);
    rig.governor.poll_at(start + Duration::from_secs(61), true);
    let class = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("granted")
        .expect("join");
    assert_eq!(class, WorkClass::Embed);
}

#[test]
fn pools_run_one_thread_each_with_their_qos_and_survive_a_panic() {
    let rig = rig(config());
    let ran = Arc::new(AtomicU32::new(0));
    let mut handles = Vec::new();
    for pool in MlPool::ALL {
        let ran = Arc::clone(&ran);
        handles.push(
            rig.governor
                .spawn_on(pool, move || {
                    assert_eq!(std::thread::current().name(), Some(pool.thread_name()));
                    ran.fetch_add(1, Ordering::SeqCst);
                })
                .expect("spawn"),
        );
    }
    let panicking = rig.governor.spawn_on(MlPool::Stt, || panic!("contained")).expect("spawn");
    panicking.join();
    let after = {
        let ran = Arc::clone(&ran);
        rig.governor.spawn_on(MlPool::Stt, move || {
            ran.fetch_add(1, Ordering::SeqCst);
        })
    }
    .expect("spawn");
    for handle in handles {
        handle.join();
    }
    assert!(after.wait(Duration::from_secs(5)));
    assert_eq!(ran.load(Ordering::SeqCst), 5);
    let mut calls = rig.inputs.qos_calls();
    calls.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        calls,
        vec![
            ("aftersight-lens".to_owned(), QosClass::Background),
            ("aftersight-ml-diarize".to_owned(), QosClass::Utility),
            ("aftersight-ml-embed".to_owned(), QosClass::Background),
            ("aftersight-ml-stt".to_owned(), QosClass::Utility),
        ]
    );
}

#[test]
fn background_work_yields_within_two_seconds_of_a_capture_latency_breach() {
    let mut config = config();
    config.latency_poll = Duration::from_millis(1_000);
    let rig = rig(config);
    let _poller = rig.governor.start().expect("poller");
    let embed = rig.governor.try_acquire(WorkClass::Embed, Cost::ONE).expect("embed");
    std::thread::sleep(Duration::from_millis(100));
    let breached = Instant::now();
    rig.metrics.record_capture_latency(4_000);
    while !embed.should_yield() {
        assert!(breached.elapsed() < Duration::from_secs(2), "no yield within 2 s");
        std::thread::sleep(Duration::from_millis(20));
    }
    let state = rig.governor.state();
    assert_eq!(state.shed_level, 1);
    assert_eq!(state.capture_p95_ms, Some(4_000));
    assert!(state.reasons.contains(&GovernorReason::CaptureLatency));
}

#[test]
fn subscribers_hear_decisions_not_every_sample_and_cpu_is_measured() {
    let rig = rig(config());
    let mut changes = rig.governor.subscribe();
    let start = Instant::now();
    rig.inputs.set_cpu_time(Some(Duration::from_secs(10)));
    rig.governor.poll_at(start, true);
    changes.mark_unchanged();
    rig.inputs.set_cpu_time(Some(Duration::from_secs(15)));
    rig.governor.poll_at(start + Duration::from_secs(10), true);
    assert_eq!(rig.governor.state().process_cpu_percent, Some(50));
    assert!(!changes.has_changed().expect("open"), "a CPU sample alone is not a change");
    rig.inputs.set_cpu_time(Some(Duration::from_secs(55)));
    rig.governor.poll_at(start + Duration::from_secs(20), true);
    assert!(changes.has_changed().expect("open"));
    let state = changes.borrow_and_update().clone();
    assert_eq!(state.process_cpu_percent, Some(400));
    assert_eq!(state.reasons, vec![GovernorReason::ProcessCpu]);
}

#[test]
fn the_state_is_machine_readings_and_decisions_only() {
    let rig = rig(config());
    rig.inputs.set_power(PowerSnapshot::battery(20));
    rig.governor.poll_now();
    let debug = format!("{:?}", rig.governor.state());
    for field in [
        "power",
        "battery_percent",
        "low_power_mode",
        "thermal",
        "process_cpu_percent",
        "capture_p95_ms",
        "shed_level",
        "stt",
        "stt_model",
        "diarize",
        "embed",
        "backfill",
        "max_ml_cores",
        "cores_in_use",
        "reasons",
    ] {
        assert!(debug.contains(field), "{field}");
    }
    assert_eq!(debug.matches(':').count(), 15, "{debug}");
}

#[test]
fn a_chat_makes_embedding_and_backfill_yield_until_it_ends() {
    let rig = rig(config());
    let governor = Arc::clone(&rig.governor);
    let embed = governor.try_acquire(WorkClass::Embed, Cost::ONE).expect("embed");
    let backfill = governor.try_acquire(WorkClass::Backfill, Cost::ONE).expect("backfill");
    assert!(!embed.should_yield() && !backfill.should_yield());

    let chat = governor.try_acquire(WorkClass::Llm, Cost::ONE).expect("chat");
    assert!(embed.should_yield(), "embedding yields while the user is chatting");
    assert!(backfill.should_yield(), "backfill yields while the user is chatting");
    drop((embed, backfill));
    assert!(governor.try_acquire(WorkClass::Embed, Cost::ONE).is_none());
    assert!(governor.try_acquire(WorkClass::Backfill, Cost::ONE).is_none());
    // Live transcription is not background work: it keeps running.
    let stt = governor.try_acquire(WorkClass::Stt, Cost::ONE).expect("stt runs beside chat");
    assert!(!stt.should_yield());
    drop(stt);

    // A waiting embed is granted once the chat ends.
    let waiter = {
        let governor = Arc::clone(&governor);
        std::thread::spawn(move || {
            governor
                .acquire_until(WorkClass::Embed, Cost::ONE, Instant::now() + Duration::from_secs(5))
                .map(|permit| permit.class())
        })
    };
    std::thread::sleep(Duration::from_millis(50));
    drop(chat);
    assert_eq!(waiter.join().expect("join"), Some(WorkClass::Embed));
}

#[test]
fn lens_work_is_lowest_priority_and_waits_for_a_chat() {
    let mut config = config();
    config.max_ml_cores = 1;
    let rig = rig(config);
    let governor = &rig.governor;
    assert_eq!(WorkClass::ALL.last(), Some(&WorkClass::Lens));
    let lens = governor.try_acquire(WorkClass::Lens, Cost::ONE).expect("idle machine");
    assert_eq!(lens.cores(), 1);
    drop(lens);
    let chat = governor.try_acquire(WorkClass::Llm, Cost::ONE).expect("chat");
    assert!(governor.try_acquire(WorkClass::Lens, Cost::ONE).is_none(), "waits for the chat");
    drop(chat);
    let embed = governor.try_acquire(WorkClass::Embed, Cost::ONE).expect("embed");
    assert!(governor.try_acquire(WorkClass::Lens, Cost::ONE).is_none(), "the core is taken");
    drop(embed);
    assert!(governor.allows(WorkClass::Lens));
}
