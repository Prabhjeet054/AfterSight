//! Pipeline behavior with scriptable backends.

use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_config::ScrubLevel;
use aftersight_core::Metrics;

use crate::event::{DropReason, SkipReason};
use crate::mock::{MockOcr, MockScreen, MockSealer, MockSink, MockSystem, MockText};
use crate::model::{AxSnapshot, PipelineConfig, TextBlock, Trigger, TriggerKind};
use crate::pipeline::{Pipeline, PipelineParts};
use crate::sink::TextOrigin;
use crate::source::OcrLevel;

fn snapshot(bundle: &str, nodes: &[&str]) -> AxSnapshot {
    AxSnapshot {
        bundle_id: bundle.to_owned(),
        app_name: bundle.to_owned(),
        window_title: None,
        url: None,
        text_nodes: nodes.iter().map(|node| (*node).to_owned()).collect(),
        contains_secure_field: false,
        is_private_window: false,
        truncated: false,
    }
}

fn config() -> PipelineConfig {
    PipelineConfig {
        min_interval_ms: 0,
        coalesce: Duration::from_millis(300),
        excluded_bundles: Vec::new(),
        excluded_title_globs: Vec::new(),
        ocr_preferred: Vec::new(),
        skip_private: true,
        pause_on_lock: true,
        enabled: true,
        scrub_level: ScrubLevel::Standard,
        jpeg_quality: 40,
        ax_deadline: Duration::from_millis(300),
        grab_deadline: Duration::from_secs(2),
        ocr_deadline: Duration::from_secs(3),
        scrub_deadline: Duration::from_millis(100),
        encode_deadline: Duration::from_secs(1),
        persist_deadline: Duration::from_secs(5),
    }
}

struct Rig {
    pipeline: Pipeline,
    screen: Arc<MockScreen>,
    text: Arc<MockText>,
}

fn start(
    screen: Arc<MockScreen>,
    text: Arc<MockText>,
    ocr: Arc<MockOcr>,
    system: Arc<MockSystem>,
    sink: &Arc<MockSink>,
    config: PipelineConfig,
) -> Rig {
    let pipeline = Pipeline::start(PipelineParts {
        screen: Arc::clone(&screen) as Arc<dyn crate::ScreenSource>,
        text: Arc::clone(&text) as Arc<dyn crate::TextSource>,
        ocr: ocr as Arc<dyn crate::OcrEngine>,
        system: system as Arc<dyn crate::SystemState>,
        sink: Arc::clone(sink) as Arc<dyn crate::FrameSink>,
        sealer: Arc::new(MockSealer::new()) as Arc<dyn crate::MediaSealer>,
        config,
        metrics: Arc::new(Metrics::new()),
    });
    Rig { pipeline, screen, text }
}

async fn quiet() {
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(300)).await;
    tokio::task::yield_now().await;
}

/// One coalesce window. Each push is yielded so the burst stays inside the
/// 64-slot trigger queue and is folded, rather than dropped as `ChannelFull`.
async fn one_window(pipeline: &Pipeline, count: u64, ts: &mut i64) {
    pipeline.push(Trigger::all(TriggerKind::Manual, *ts));
    *ts += 1;
    tokio::task::yield_now().await;
    for _ in 1..count {
        pipeline.push(Trigger::all(TriggerKind::Manual, *ts));
        *ts += 1;
        tokio::task::yield_now().await;
    }
    tokio::time::advance(Duration::from_millis(300)).await;
    tokio::task::yield_now().await;
    pipeline.settled().await;
}

fn accounts(stats: &crate::PipelineStats) -> String {
    format!(
        "triggers={} coalesced={} fanout={} persisted={} skipped={} dropped={} locked={} paused={} unchanged={} backpressure={} timeout={}",
        stats.triggers,
        stats.coalesced_away,
        stats.fanout,
        stats.persisted,
        stats.skipped_total(),
        stats.dropped_total(),
        stats.skipped(SkipReason::Locked),
        stats.skipped(SkipReason::Paused),
        stats.skipped(SkipReason::Unchanged),
        stats.dropped(DropReason::Backpressure),
        stats.dropped(DropReason::StageTimeout),
    )
}

#[tokio::test(start_paused = true)]
async fn fifty_triggers_across_two_hundred_ms_grab_once() {
    let screen = Arc::new(MockScreen::new(1, 8, 8, 20));
    let text = Arc::new(MockText::new(snapshot("com.example.Notes", &["hello"])));
    let rig = start(
        Arc::clone(&screen),
        Arc::clone(&text),
        Arc::new(MockOcr::new(Vec::new(), Duration::ZERO)),
        Arc::new(MockSystem::new()),
        &Arc::new(MockSink::new()),
        config(),
    );
    rig.pipeline.push(Trigger::one(TriggerKind::WindowFocus, 1, 1));
    tokio::task::yield_now().await;
    for index in 1..50 {
        tokio::time::advance(Duration::from_millis(4)).await;
        rig.pipeline.push(Trigger::one(TriggerKind::AppSwitch, index + 1, 1));
        tokio::task::yield_now().await;
    }
    tokio::time::advance(Duration::from_millis(104)).await;
    rig.pipeline.settled().await;
    let stats = rig.pipeline.stats();
    assert!(stats.balanced(), "{}", accounts(&stats));
    assert_eq!(stats.triggers, 50, "{}", accounts(&stats));
    assert_eq!(stats.coalesced_away, 49, "{}", accounts(&stats));
    assert_eq!(stats.persisted, 1, "{}", accounts(&stats));
    assert_eq!(stats.skipped_total(), 0, "{}", accounts(&stats));
    assert_eq!(stats.dropped_total(), 0, "{}", accounts(&stats));
    assert_eq!(rig.screen.calls(), 1);
    eprintln!("debounce {}", accounts(&stats));
}

#[tokio::test(start_paused = true)]
async fn one_thousand_triggers_balance_with_exact_reasons() {
    let screen = Arc::new(MockScreen::new(1, 8, 8, 20));
    let text = Arc::new(MockText::new(snapshot("com.example.Notes", &["alpha"])));
    let system = Arc::new(MockSystem::new());
    let sink = Arc::new(MockSink::new());
    let rig = start(
        Arc::clone(&screen),
        Arc::clone(&text),
        Arc::new(MockOcr::new(Vec::new(), Duration::ZERO)),
        Arc::clone(&system),
        &sink,
        config(),
    );
    let mut ts = 1_i64;
    one_window(&rig.pipeline, 400, &mut ts).await;

    system.set_locked(true);
    one_window(&rig.pipeline, 200, &mut ts).await;
    system.set_locked(false);

    system.set_paused(true);
    one_window(&rig.pipeline, 150, &mut ts).await;
    system.set_paused(false);

    text.set_snapshot(snapshot("com.example.Notes", &["delta"]));
    sink.refuse_next(1);
    one_window(&rig.pipeline, 100, &mut ts).await;

    text.set_snapshot(snapshot("com.example.Notes", &["echo"]));
    one_window(&rig.pipeline, 100, &mut ts).await;
    one_window(&rig.pipeline, 50, &mut ts).await;

    let stats = rig.pipeline.stats();
    assert!(stats.balanced(), "{}", accounts(&stats));
    assert_eq!(stats.triggers, 1000, "{}", accounts(&stats));
    assert_eq!(stats.fanout, 0, "{}", accounts(&stats));
    assert_eq!(stats.coalesced_away, 994, "{}", accounts(&stats));
    assert_eq!(stats.persisted, 2, "{}", accounts(&stats));
    assert_eq!(stats.skipped(SkipReason::Locked), 1, "{}", accounts(&stats));
    assert_eq!(stats.skipped(SkipReason::Paused), 1, "{}", accounts(&stats));
    assert_eq!(stats.skipped(SkipReason::Unchanged), 1, "{}", accounts(&stats));
    assert_eq!(stats.skipped_total(), 3, "{}", accounts(&stats));
    assert_eq!(stats.dropped(DropReason::Backpressure), 1, "{}", accounts(&stats));
    assert_eq!(stats.dropped_total(), 1, "{}", accounts(&stats));
    let after_coalesce = stats.triggers - stats.coalesced_away;
    assert_eq!(stats.persisted + stats.skipped_total() + stats.dropped_total(), after_coalesce);
    assert_eq!(sink.accepted(), 2);
    assert_eq!(rig.screen.calls(), 4);
    assert_eq!(rig.text.calls(), 4);
    eprintln!("thousand {stats}", stats = accounts(&stats));
}

#[tokio::test(start_paused = true)]
async fn locked_or_paused_gate_never_grabs() {
    let screen = Arc::new(MockScreen::new(1, 8, 8, 20));
    let text = Arc::new(MockText::new(snapshot("com.example.Notes", &["hello"])));
    let system = Arc::new(MockSystem::new());
    system.set_locked(true);
    let rig = start(
        Arc::clone(&screen),
        Arc::clone(&text),
        Arc::new(MockOcr::new(Vec::new(), Duration::ZERO)),
        Arc::clone(&system),
        &Arc::new(MockSink::new()),
        config(),
    );
    rig.pipeline.push(Trigger::all(TriggerKind::AppSwitch, 1));
    quiet().await;
    rig.pipeline.settled().await;
    system.set_locked(false);
    system.set_paused(true);
    rig.pipeline.push(Trigger::all(TriggerKind::Manual, 2));
    quiet().await;
    rig.pipeline.settled().await;
    assert_eq!(rig.screen.calls(), 0);
    assert_eq!(rig.text.calls(), 0);
    let stats = rig.pipeline.stats();
    assert!(stats.balanced(), "{}", accounts(&stats));
    assert_eq!(stats.skipped(SkipReason::Locked), 1, "{}", accounts(&stats));
    assert_eq!(stats.skipped(SkipReason::Paused), 1, "{}", accounts(&stats));
    assert_eq!(stats.persisted, 0, "{}", accounts(&stats));
}

#[tokio::test(start_paused = true)]
async fn backpressure_drops_then_the_writer_drains() {
    let sink = Arc::new(MockSink::new());
    sink.refuse_next(3);
    let text = Arc::new(MockText::new(snapshot("com.example.Notes", &["one"])));
    let rig = start(
        Arc::new(MockScreen::new(1, 8, 8, 20)),
        Arc::clone(&text),
        Arc::new(MockOcr::new(Vec::new(), Duration::ZERO)),
        Arc::new(MockSystem::new()),
        &sink,
        config(),
    );
    for (index, node) in ["one", "two", "three"].into_iter().enumerate() {
        text.set_snapshot(snapshot("com.example.Notes", &[node]));
        let ts = i64::try_from(index).unwrap_or(0) + 1;
        rig.pipeline.push(Trigger::all(TriggerKind::Manual, ts));
        quiet().await;
        rig.pipeline.settled().await;
    }
    let mid = rig.pipeline.stats();
    assert!(mid.balanced(), "{}", accounts(&mid));
    assert_eq!(mid.dropped(DropReason::Backpressure), 3, "{}", accounts(&mid));
    assert_eq!(mid.persisted, 0, "{}", accounts(&mid));
    assert_eq!(sink.accepted(), 0);
    for (index, node) in ["four", "five"].into_iter().enumerate() {
        text.set_snapshot(snapshot("com.example.Notes", &[node]));
        let ts = i64::try_from(index).unwrap_or(0) + 10;
        rig.pipeline.push(Trigger::all(TriggerKind::Manual, ts));
        quiet().await;
        rig.pipeline.settled().await;
    }
    let stats = rig.pipeline.stats();
    assert!(stats.balanced(), "{}", accounts(&stats));
    assert_eq!(stats.dropped(DropReason::Backpressure), 3, "{}", accounts(&stats));
    assert_eq!(stats.dropped_total(), 3, "{}", accounts(&stats));
    assert_eq!(stats.persisted, 2, "{}", accounts(&stats));
    assert_eq!(sink.accepted(), 2);
}

#[tokio::test(start_paused = true)]
async fn five_second_ocr_times_out_while_ax_persists() {
    let mut settings = config();
    settings.ocr_deadline = Duration::from_millis(100);
    let text = Arc::new(MockText::new(snapshot("com.example.Empty", &[])));
    let ocr = Arc::new(MockOcr::new(vec![TextBlock::new("from ocr")], Duration::from_secs(5)));
    let rig = start(
        Arc::new(MockScreen::new(1, 8, 8, 20)),
        Arc::clone(&text),
        Arc::clone(&ocr),
        Arc::new(MockSystem::new()),
        &Arc::new(MockSink::new()),
        settings,
    );
    rig.pipeline.push(Trigger::all(TriggerKind::WindowFocus, 1));
    quiet().await;
    let worker_started = Instant::now();
    while ocr.calls() == 0 {
        assert!(worker_started.elapsed() < Duration::from_secs(1), "ocr worker did not start");
        tokio::task::yield_now().await;
    }
    text.set_snapshot(snapshot("com.example.Notes", &["visible"]));
    let mut slowest_push = Duration::ZERO;
    let ax_started = Instant::now();
    for index in 0..10 {
        let started = Instant::now();
        rig.pipeline.push(Trigger::all(TriggerKind::Manual, index + 2));
        slowest_push = slowest_push.max(started.elapsed());
    }
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(100)).await;
    tokio::time::advance(Duration::from_millis(200)).await;
    rig.pipeline.settled().await;
    let ax_elapsed = ax_started.elapsed();
    let stats = rig.pipeline.stats();
    assert!(stats.balanced(), "{}", accounts(&stats));
    assert_eq!(stats.dropped(DropReason::StageTimeout), 1, "{}", accounts(&stats));
    assert_eq!(stats.persisted, 1, "{}", accounts(&stats));
    assert_eq!(stats.coalesced_away, 9, "{}", accounts(&stats));
    assert_eq!(ocr.calls(), 1);
    assert!(slowest_push < Duration::from_millis(1), "{slowest_push:?}");
    assert!(ax_elapsed < Duration::from_secs(1), "{ax_elapsed:?}");
    let join_started = Instant::now();
    drop(rig);
    tokio::task::yield_now().await;
    let join_wait = join_started.elapsed();
    assert!(join_wait >= Duration::from_secs(3), "{join_wait:?}");
    eprintln!(
        "ocr push={slowest_push:?} ax_path={ax_elapsed:?} worker_join={join_wait:?} {}",
        accounts(&stats)
    );
}

#[tokio::test(start_paused = true)]
async fn empty_accessibility_text_is_stored_as_ocr() {
    let sink = Arc::new(MockSink::new());
    let ocr = Arc::new(MockOcr::new(vec![TextBlock::new("seen")], Duration::ZERO));
    let rig = start(
        Arc::new(MockScreen::new(1, 8, 8, 20)),
        Arc::new(MockText::new(snapshot("com.example.Empty", &[]))),
        Arc::clone(&ocr),
        Arc::new(MockSystem::new()),
        &sink,
        config(),
    );
    rig.pipeline.push(Trigger::all(TriggerKind::WindowFocus, 1));
    quiet().await;
    rig.pipeline.settled().await;
    assert_eq!(sink.origins(), vec![TextOrigin::Ocr]);
    assert_eq!(crate::stored_text_source(TextOrigin::Ocr).as_str(), "ocr");
    assert_eq!(ocr.level(), Some(OcrLevel::Fast));
    assert_eq!(rig.pipeline.last_mean_abs_diff(1), Some(0));
}

#[tokio::test(start_paused = true)]
async fn ocr_preferred_runs_when_accessibility_has_text() {
    let sink = Arc::new(MockSink::new());
    let ocr = Arc::new(MockOcr::new(vec![TextBlock::new("canvas")], Duration::ZERO));
    let mut settings = config();
    settings.ocr_preferred = vec!["com.example.Canvas".to_owned()];
    let rig = start(
        Arc::new(MockScreen::new(1, 8, 8, 20)),
        Arc::new(MockText::new(snapshot("com.example.Canvas", &["tree"]))),
        Arc::clone(&ocr),
        Arc::new(MockSystem::new()),
        &sink,
        settings,
    );
    rig.pipeline.push(Trigger::all(TriggerKind::Manual, 1));
    quiet().await;
    rig.pipeline.settled().await;
    assert_eq!(ocr.calls(), 1);
    assert_eq!(sink.origins(), vec![TextOrigin::Ocr]);
}

#[tokio::test(start_paused = true)]
async fn idle_trigger_uses_accurate_ocr() {
    let ocr = Arc::new(MockOcr::new(vec![TextBlock::new("idle")], Duration::ZERO));
    let rig = start(
        Arc::new(MockScreen::new(1, 8, 8, 20)),
        Arc::new(MockText::new(snapshot("com.example.Empty", &[]))),
        Arc::clone(&ocr),
        Arc::new(MockSystem::new()),
        &Arc::new(MockSink::new()),
        config(),
    );
    rig.pipeline.push(Trigger::all(TriggerKind::Idle, 1));
    quiet().await;
    rig.pipeline.settled().await;
    assert_eq!(ocr.level(), Some(OcrLevel::Accurate));
}
