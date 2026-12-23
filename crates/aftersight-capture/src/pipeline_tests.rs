//! Pipeline behavior with scriptable backends.

use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_config::ScrubLevel;
use aftersight_core::Metrics;

use crate::event::{DropReason, SkipReason};
use crate::mock::{MockOcr, MockScreen, MockSealer, MockSink, MockSystem, MockText};
use crate::model::{AxSnapshot, PipelineConfig, TextBlock, Trigger, TriggerKind};
use crate::pipeline::{Pipeline, PipelineParts};
use crate::region::{place_rect, NodeFrame, Placement, ScreenRect};
use crate::sink::TextOrigin;
use crate::source::OcrLevel;
use aftersight_scrub::{NormalizedBox, RegionRedactor};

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
    sealer: Arc<MockSealer>,
    sink: Arc<MockSink>,
    metrics: Arc<Metrics>,
}

fn start(
    screen: Arc<MockScreen>,
    text: Arc<MockText>,
    ocr: Arc<MockOcr>,
    system: Arc<MockSystem>,
    sink: &Arc<MockSink>,
    config: PipelineConfig,
) -> Rig {
    let sealer = Arc::new(MockSealer::new());
    let metrics = Arc::new(Metrics::new());
    let pipeline = Pipeline::start(PipelineParts {
        screen: Arc::clone(&screen) as Arc<dyn crate::ScreenSource>,
        text: Arc::clone(&text) as Arc<dyn crate::TextSource>,
        ocr: ocr as Arc<dyn crate::OcrEngine>,
        system: system as Arc<dyn crate::SystemState>,
        sink: Arc::clone(sink) as Arc<dyn crate::FrameSink>,
        sealer: Arc::clone(&sealer) as Arc<dyn crate::MediaSealer>,
        config,
        metrics: Arc::clone(&metrics),
    });
    Rig { pipeline, screen, text, sealer, sink: Arc::clone(sink), metrics }
}

async fn quiet() {
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(300)).await;
    tokio::task::yield_now().await;
}

/// `settled()` for a frame that goes through OCR.
///
/// OCR runs on the pool's own threads, which tokio's paused clock does not
/// track. `settled()` parks the runtime, and an idle runtime with a paused
/// clock jumps to the next timer: the OCR deadline fires before the worker
/// replies whenever that thread is scheduled late. Yielding keeps the runtime
/// busy, so the clock only moves through `advance` and the worker replies in
/// real time.
async fn settled_after_ocr(pipeline: &Pipeline) {
    let started = std::time::Instant::now();
    while !pipeline.idle() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the pipeline did not settle: {}",
            accounts(&pipeline.stats())
        );
        tokio::task::yield_now().await;
    }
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
async fn five_second_ocr_times_out_and_an_unchecked_picture_is_not_stored() {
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
    // The empty-text frame needs the picture for its text, so a stuck OCR
    // drops it. The accessibility frame keeps its text and stores no image.
    assert_eq!(stats.dropped(DropReason::StageTimeout), 1, "{}", accounts(&stats));
    assert_eq!(stats.persisted, 1, "{}", accounts(&stats));
    assert_eq!(stats.coalesced_away, 9, "{}", accounts(&stats));
    assert!(ocr.calls() >= 1);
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
    settled_after_ocr(&rig.pipeline).await;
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
    settled_after_ocr(&rig.pipeline).await;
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
    settled_after_ocr(&rig.pipeline).await;
    assert_eq!(ocr.level(), Some(OcrLevel::Accurate));
}

#[tokio::test(start_paused = true)]
async fn protected_content_is_dropped_before_pixels() {
    let screen = Arc::new(MockScreen::new(1, 8, 8, 20));
    screen.set_protected(true);
    let rig = start(
        Arc::clone(&screen),
        Arc::new(MockText::new(snapshot("com.example.Notes", &["hello"]))),
        Arc::new(MockOcr::new(vec![], Duration::ZERO)),
        Arc::new(MockSystem::new()),
        &Arc::new(MockSink::new()),
        config(),
    );
    assert_eq!(rig.pipeline.menu_indicator(), crate::MenuIndicator::Recording);
    rig.pipeline.push(Trigger::all(TriggerKind::WindowFocus, 1));
    quiet().await;
    rig.pipeline.settled().await;
    assert_eq!(screen.calls(), 0);
    assert_eq!(rig.pipeline.stats().skipped(SkipReason::Protected), 1);
    assert_eq!(rig.pipeline.apply(crate::Transition::Pause), Ok(crate::CaptureState::Paused));
    assert_eq!(rig.pipeline.menu_indicator(), crate::MenuIndicator::Paused);
}

#[tokio::test(start_paused = true)]
async fn an_excluded_window_on_the_monitor_skips_before_the_grab() {
    let screen = Arc::new(MockScreen::new(1, 8, 8, 20));
    screen.set_excluded_visible(true);
    let sink = Arc::new(MockSink::new());
    let rig = start(
        Arc::clone(&screen),
        Arc::new(MockText::new(snapshot("com.example.Notes", &["hello"]))),
        Arc::new(MockOcr::new(vec![], Duration::ZERO)),
        Arc::new(MockSystem::new()),
        &sink,
        config(),
    );
    rig.pipeline.push(Trigger::all(TriggerKind::Idle, 1));
    quiet().await;
    rig.pipeline.settled().await;
    assert_eq!(screen.calls(), 0, "nothing was grabbed");
    assert_eq!(sink.accepted(), 0);
    assert_eq!(rig.pipeline.stats().skipped(SkipReason::ExcludedVisible), 1);
}

#[tokio::test(start_paused = true)]
async fn an_excluded_window_found_inside_the_grab_is_a_skip_not_a_drop() {
    let screen = Arc::new(MockScreen::new(1, 8, 8, 20));
    screen.set_refuse_in_grab(true);
    let sink = Arc::new(MockSink::new());
    let rig = start(
        Arc::clone(&screen),
        Arc::new(MockText::new(snapshot("com.example.Notes", &["hello"]))),
        Arc::new(MockOcr::new(vec![], Duration::ZERO)),
        Arc::new(MockSystem::new()),
        &sink,
        config(),
    );
    rig.pipeline.push(Trigger::all(TriggerKind::Idle, 1));
    quiet().await;
    rig.pipeline.settled().await;
    assert_eq!(sink.accepted(), 0);
    let stats = rig.pipeline.stats();
    assert_eq!(stats.skipped(SkipReason::ExcludedVisible), 1);
    assert_eq!(stats.dropped(crate::DropReason::Rejected), 0);
}

#[tokio::test(start_paused = true)]
async fn a_private_key_keeps_scrubbed_text_and_drops_the_image() {
    let pem = "-----BEGIN PRIVATE KEY-----\nMIIB\n-----END PRIVATE KEY-----";
    let rig = start(
        Arc::new(MockScreen::new(1, 8, 8, 20)),
        Arc::new(MockText::new(snapshot("com.example.Notes", &[pem]))),
        Arc::new(MockOcr::new(vec![], Duration::ZERO)),
        Arc::new(MockSystem::new()),
        &Arc::new(MockSink::new()),
        config(),
    );
    rig.pipeline.push(Trigger::all(TriggerKind::WindowFocus, 1));
    quiet().await;
    settled_after_ocr(&rig.pipeline).await;
    assert_eq!(rig.sealer.frames(), 0);
    let stored = rig.sink.frames();
    assert_eq!(stored.len(), 1);
    assert!(stored[0].media_path.is_none());
    assert!(stored[0].text.contains("[REDACTED:PRIVATEKEY]"));
    assert!(!stored[0].text.contains("PRIVATE KEY"));
    assert!(stored[0].redaction_count >= 1);
}

#[tokio::test(start_paused = true)]
async fn a_private_key_behind_the_front_window_drops_the_image() {
    // Dashes dropped, the way a fast OCR pass often returns the header.
    let pem = "BEGIN PRIVATE KEY MIIB END PRIVATE KEY";
    let sink = Arc::new(MockSink::new());
    let ocr = Arc::new(MockOcr::new(vec![TextBlock::new(pem)], Duration::ZERO));
    let rig = start(
        Arc::new(MockScreen::new(1, 8, 8, 20)),
        Arc::new(MockText::new(snapshot("com.example.Notes", &["visible notes"]))),
        Arc::clone(&ocr),
        Arc::new(MockSystem::new()),
        &sink,
        config(),
    );
    rig.pipeline.push(Trigger::all(TriggerKind::WindowFocus, 1));
    quiet().await;
    settled_after_ocr(&rig.pipeline).await;
    assert_eq!(ocr.calls(), 1);
    assert_eq!(rig.sealer.frames(), 0);
    let stored = sink.frames();
    assert_eq!(stored.len(), 1);
    assert!(stored[0].media_path.is_none());
    assert!(stored[0].text.contains("visible notes"));
    assert!(!stored[0].text.contains("PRIVATE KEY"));
}

#[tokio::test(start_paused = true)]
async fn title_and_url_are_scrubbed_before_the_row_is_stored() {
    let mut shot = snapshot("com.example.Notes", &["visible notes"]);
    shot.window_title = Some("invoice sk_live_abcdefghij".to_owned());
    shot.url =
        Some("https://user:pw@example.com/sk_live_abcdefghij?token=abc&page=2#frag".to_owned());
    let rig = start(
        Arc::new(MockScreen::new(1, 8, 8, 20)),
        Arc::new(MockText::new(shot)),
        Arc::new(MockOcr::new(vec![], Duration::ZERO)),
        Arc::new(MockSystem::new()),
        &Arc::new(MockSink::new()),
        config(),
    );
    rig.pipeline.push(Trigger::all(TriggerKind::WindowFocus, 1));
    quiet().await;
    settled_after_ocr(&rig.pipeline).await;
    let stored = rig.sink.frames();
    assert_eq!(stored.len(), 1);
    let title = stored[0].window_title.as_deref().unwrap_or("");
    let url = stored[0].url.as_deref().unwrap_or("");
    assert!(title.contains("[REDACTED:STRIPEKEY]"));
    assert!(!title.contains("sk_live_abcdefghij"));
    assert!(!url.contains("user:pw"));
    assert!(!url.contains("sk_live_abcdefghij"));
    assert!(!url.contains("#frag"));
    assert!(url.contains("[REDACTED:STRIPEKEY]"));
    assert!(url.contains("page=2"));
    assert!(url.contains("token=[REDACTED]"));
    // The title and address bars have no box: the frame is stored as text only.
    assert!(stored[0].media_path.is_none());
    assert_eq!(rig.metrics.snapshot().frames_image_dropped_unmapped, 1);
}

/// The JPEG the pipeline must produce for a `width` × `height` frame of
/// `fill` with `regions` painted over, at the test quality.
fn painted_jpeg(width: u32, height: u32, fill: u8, regions: &[NormalizedBox]) -> Vec<u8> {
    let mut buffer = crate::RgbaBuffer::new();
    buffer.prepare(width, height);
    buffer.bytes_mut().fill(fill);
    RegionRedactor.paint(buffer.bytes_mut(), width, height, regions).expect("paint");
    let mut jpeg = Vec::new();
    crate::encode::encode_jpeg_into(&buffer, config().jpeg_quality, &mut jpeg).expect("encode");
    jpeg
}

#[tokio::test(start_paused = true)]
async fn an_accessibility_hit_is_painted_over_before_encoding() {
    // A Retina display at (100, 50) pt, 20 × 10 pt, captured at 2×: 40 × 20 px.
    let screen = Arc::new(MockScreen::new(1, 40, 20, 20));
    let shown = ScreenRect { x: 100.0, y: 50.0, width: 20.0, height: 10.0 };
    screen.set_shown(Some(shown));
    let text =
        Arc::new(MockText::new(snapshot("com.example.Notes", &["Invoices", "sk_live_abcdefghij"])));
    let node = ScreenRect { x: 102.0, y: 52.0, width: 5.0, height: 2.0 };
    text.set_frames(vec![NodeFrame { node: 1, rect: node }]);
    let rig = start(
        screen,
        text,
        Arc::new(MockOcr::new(vec![], Duration::ZERO)),
        Arc::new(MockSystem::new()),
        &Arc::new(MockSink::new()),
        config(),
    );
    rig.pipeline.push(Trigger::all(TriggerKind::WindowFocus, 1));
    quiet().await;
    settled_after_ocr(&rig.pipeline).await;
    let stored = rig.sink.frames();
    assert_eq!(stored.len(), 1);
    assert!(stored[0].media_path.is_some(), "a placed hit keeps the painted image");
    assert!(!stored[0].text.contains("sk_live_abcdefghij"));
    let Placement::Paint(region) = place_rect(node, Some(shown)) else {
        panic!("the node is on the image");
    };
    let sealed = rig.sealer.last_jpeg().expect("sealed bytes");
    assert_eq!(sealed, painted_jpeg(40, 20, 20, &[region]), "the sealed JPEG is the painted frame");
    assert_ne!(sealed, painted_jpeg(40, 20, 20, &[]), "the frame was painted");
    assert_eq!(stored[0].boxes.len(), 1);
    assert!(stored[0].boxes[0].redacted);
    assert_eq!(stored[0].boxes[0].text, "[REDACTED:STRIPEKEY]");
    let metrics = rig.metrics.snapshot();
    assert_eq!(metrics.frames_image_redacted, 1);
    assert_eq!(metrics.frames_image_dropped_unmapped, 0);
}

#[tokio::test(start_paused = true)]
async fn a_hit_that_cannot_be_placed_stores_text_only_and_is_counted() {
    // No element frame, no screen geometry, a frame from another display,
    // and a degenerate frame: each one is a mapping failure.
    let shown = ScreenRect { x: 0.0, y: 0.0, width: 40.0, height: 20.0 };
    let cases: [(Option<ScreenRect>, Vec<NodeFrame>); 3] = [
        (Some(shown), Vec::new()),
        (
            None,
            vec![NodeFrame {
                node: 0,
                rect: ScreenRect { x: 1.0, y: 1.0, width: 4.0, height: 2.0 },
            }],
        ),
        (
            Some(shown),
            vec![NodeFrame {
                node: 0,
                rect: ScreenRect { x: 1.0, y: 1.0, width: 0.0, height: 2.0 },
            }],
        ),
    ];
    for (shown, frames) in cases {
        let screen = Arc::new(MockScreen::new(1, 40, 20, 20));
        screen.set_shown(shown);
        let text = Arc::new(MockText::new(snapshot("com.example.Notes", &["sk_live_abcdefghij"])));
        text.set_frames(frames);
        let rig = start(
            screen,
            text,
            Arc::new(MockOcr::new(vec![], Duration::ZERO)),
            Arc::new(MockSystem::new()),
            &Arc::new(MockSink::new()),
            config(),
        );
        rig.pipeline.push(Trigger::all(TriggerKind::WindowFocus, 1));
        quiet().await;
        settled_after_ocr(&rig.pipeline).await;
        assert_eq!(rig.sealer.frames(), 0, "no image is sealed");
        let stored = rig.sink.frames();
        assert_eq!(stored.len(), 1, "the text is still stored");
        assert!(stored[0].media_path.is_none());
        assert!(stored[0].text.contains("[REDACTED:STRIPEKEY]"));
        assert!(stored[0].redaction_count >= 1);
        assert_eq!(rig.metrics.snapshot().frames_image_dropped_unmapped, 1);
        assert_eq!(rig.metrics.snapshot().frames_image_redacted, 0);
    }
}

#[tokio::test(start_paused = true)]
async fn a_hit_on_another_display_needs_no_paint() {
    let screen = Arc::new(MockScreen::new(1, 40, 20, 20));
    screen.set_shown(Some(ScreenRect { x: 0.0, y: 0.0, width: 40.0, height: 20.0 }));
    let text = Arc::new(MockText::new(snapshot("com.example.Notes", &["sk_live_abcdefghij"])));
    let elsewhere = ScreenRect { x: -500.0, y: 0.0, width: 40.0, height: 10.0 };
    text.set_frames(vec![NodeFrame { node: 0, rect: elsewhere }]);
    let rig = start(
        screen,
        text,
        Arc::new(MockOcr::new(vec![], Duration::ZERO)),
        Arc::new(MockSystem::new()),
        &Arc::new(MockSink::new()),
        config(),
    );
    rig.pipeline.push(Trigger::all(TriggerKind::WindowFocus, 1));
    quiet().await;
    settled_after_ocr(&rig.pipeline).await;
    let stored = rig.sink.frames();
    assert!(stored[0].media_path.is_some());
    assert_eq!(rig.sealer.last_jpeg().expect("sealed"), painted_jpeg(40, 20, 20, &[]));
    assert_eq!(rig.metrics.snapshot().frames_image_dropped_unmapped, 0);
}

#[tokio::test(start_paused = true)]
async fn ocr_hits_are_painted_from_their_blocks_and_boxes_are_stored() {
    let key = NormalizedBox { x: 0.25, y: 0.5, width: 0.5, height: 0.25 };
    let blocks = vec![
        TextBlock { text: "Invoices".to_owned(), x: 0.0, y: 0.0, width: 0.5, height: 0.25 },
        TextBlock {
            text: "sk_live_abcdefghij".to_owned(),
            x: key.x,
            y: key.y,
            width: key.width,
            height: key.height,
        },
    ];
    let mut config = config();
    config.ocr_preferred = vec!["com.example.Notes".to_owned()];
    let rig = start(
        Arc::new(MockScreen::new(1, 40, 20, 20)),
        Arc::new(MockText::new(snapshot("com.example.Notes", &["ax text"]))),
        Arc::new(MockOcr::new(blocks, Duration::ZERO)),
        Arc::new(MockSystem::new()),
        &Arc::new(MockSink::new()),
        config,
    );
    rig.pipeline.push(Trigger::all(TriggerKind::WindowFocus, 1));
    quiet().await;
    settled_after_ocr(&rig.pipeline).await;
    let stored = rig.sink.frames();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].origin, TextOrigin::Ocr);
    assert!(stored[0].media_path.is_some());
    assert_eq!(rig.sealer.last_jpeg().expect("sealed"), painted_jpeg(40, 20, 20, &[key]));
    let boxes = &stored[0].boxes;
    assert_eq!(boxes.len(), 2, "clean OCR boxes are stored too");
    assert!(!boxes[0].redacted && boxes[0].text == "Invoices");
    assert!(boxes[1].redacted && boxes[1].text == "[REDACTED:STRIPEKEY]");
}

#[tokio::test(start_paused = true)]
async fn an_ocr_hit_without_a_box_drops_the_image() {
    let mut config = config();
    config.ocr_preferred = vec!["com.example.Notes".to_owned()];
    let rig = start(
        Arc::new(MockScreen::new(1, 40, 20, 20)),
        Arc::new(MockText::new(snapshot("com.example.Notes", &["ax text"]))),
        Arc::new(MockOcr::new(vec![TextBlock::new("sk_live_abcdefghij")], Duration::ZERO)),
        Arc::new(MockSystem::new()),
        &Arc::new(MockSink::new()),
        config,
    );
    rig.pipeline.push(Trigger::all(TriggerKind::WindowFocus, 1));
    quiet().await;
    settled_after_ocr(&rig.pipeline).await;
    let stored = rig.sink.frames();
    assert!(stored[0].media_path.is_none());
    assert_eq!(rig.sealer.frames(), 0);
    assert_eq!(rig.metrics.snapshot().frames_image_dropped_unmapped, 1);
}

#[tokio::test(start_paused = true)]
async fn every_pre_pixel_gate_makes_zero_capture_calls() {
    check_system_gate(SkipReason::Disabled, |config, _system, pipeline| {
        config.enabled = false;
        let _ = pipeline;
    })
    .await;
    check_system_gate(SkipReason::Faulted, |_config, _system, pipeline| {
        assert_eq!(
            pipeline.apply(crate::Transition::Fault(crate::FaultReason::DbFault)),
            Ok(crate::CaptureState::Faulted(crate::FaultReason::DbFault))
        );
    })
    .await;
    check_system_gate(SkipReason::Disk, |_config, _system, pipeline| {
        pipeline.set_disk_blocked(true);
    })
    .await;
    check_system_gate(SkipReason::Sleeping, |_config, system, _pipeline| {
        system.set_sleeping(true);
    })
    .await;
    check_system_gate(SkipReason::Locked, |_config, system, _pipeline| {
        system.set_locked(true);
    })
    .await;
    check_system_gate(SkipReason::Paused, |_config, system, _pipeline| {
        system.set_paused(true);
    })
    .await;

    let mut secure = snapshot("com.example.Notes", &["hello"]);
    secure.contains_secure_field = true;
    check_metadata_gate(SkipReason::SecureField, secure, config()).await;

    let mut private = snapshot("com.example.Browser", &["hello"]);
    private.is_private_window = true;
    check_metadata_gate(SkipReason::PrivateWindow, private, config()).await;

    let mut excluded = config();
    excluded.excluded_bundles = vec!["com.example.Vault".to_owned()];
    check_metadata_gate(SkipReason::Excluded, snapshot("com.example.Vault", &["hello"]), excluded)
        .await;

    let mut titled = snapshot("com.example.Notes", &["hello"]);
    titled.window_title = Some("Account — 1Password".to_owned());
    let mut globs = config();
    globs.excluded_title_globs = vec!["*1Password*".to_owned()];
    check_metadata_gate(SkipReason::Excluded, titled, globs).await;

    check_metadata_gate(
        SkipReason::Protected,
        snapshot("com.example.Player", &["hello"]),
        config(),
    )
    .await;
}

async fn check_system_gate(
    reason: SkipReason,
    prepare: impl Fn(&mut PipelineConfig, &MockSystem, &Pipeline),
) {
    let screen = Arc::new(MockScreen::new(1, 8, 8, 20));
    let text = Arc::new(MockText::new(snapshot("com.example.Notes", &["hello"])));
    let system = Arc::new(MockSystem::new());
    let metrics = Arc::new(Metrics::new());
    let mut settings = config();
    let pipeline = Pipeline::start(PipelineParts {
        screen: Arc::clone(&screen) as Arc<dyn crate::ScreenSource>,
        text: Arc::clone(&text) as Arc<dyn crate::TextSource>,
        ocr: Arc::new(MockOcr::new(vec![], Duration::ZERO)) as Arc<dyn crate::OcrEngine>,
        system: Arc::clone(&system) as Arc<dyn crate::SystemState>,
        sink: Arc::new(MockSink::new()) as Arc<dyn crate::FrameSink>,
        sealer: Arc::new(MockSealer::new()) as Arc<dyn crate::MediaSealer>,
        config: settings.clone(),
        metrics: Arc::clone(&metrics),
    });
    prepare(&mut settings, &system, &pipeline);
    // `settings` was moved into the pipeline. System and state changes are live.
    // Enabled is read from the config stored at start, so rebuild when it changes.
    if reason == SkipReason::Disabled {
        drop(pipeline);
        settings.enabled = false;
        let pipeline = Pipeline::start(PipelineParts {
            screen: Arc::clone(&screen) as Arc<dyn crate::ScreenSource>,
            text: Arc::clone(&text) as Arc<dyn crate::TextSource>,
            ocr: Arc::new(MockOcr::new(vec![], Duration::ZERO)) as Arc<dyn crate::OcrEngine>,
            system: Arc::clone(&system) as Arc<dyn crate::SystemState>,
            sink: Arc::new(MockSink::new()) as Arc<dyn crate::FrameSink>,
            sealer: Arc::new(MockSealer::new()) as Arc<dyn crate::MediaSealer>,
            config: settings,
            metrics: Arc::clone(&metrics),
        });
        push_one(&pipeline, 10).await;
        assert_eq!(screen.calls(), 0, "{reason:?}");
        assert_eq!(text.calls(), 0, "{reason:?}");
        assert_eq!(pipeline.stats().skipped(reason), 1, "{reason:?}");
        assert_eq!(metrics.snapshot().gate_skips[reason as usize], 1, "{reason:?}");
        return;
    }
    push_one(&pipeline, 10).await;
    assert_eq!(screen.calls(), 0, "{reason:?}");
    assert_eq!(text.calls(), 0, "{reason:?}");
    assert_eq!(pipeline.stats().skipped(reason), 1, "{reason:?}");
    assert_eq!(metrics.snapshot().gate_skips[reason as usize], 1, "{reason:?}");
}

async fn check_metadata_gate(reason: SkipReason, shot: AxSnapshot, settings: PipelineConfig) {
    let screen = Arc::new(MockScreen::new(1, 8, 8, 20));
    if reason == SkipReason::Protected {
        screen.set_protected(true);
    }
    let text = Arc::new(MockText::new(shot));
    let metrics = Arc::new(Metrics::new());
    let pipeline = Pipeline::start(PipelineParts {
        screen: Arc::clone(&screen) as Arc<dyn crate::ScreenSource>,
        text: Arc::clone(&text) as Arc<dyn crate::TextSource>,
        ocr: Arc::new(MockOcr::new(vec![], Duration::ZERO)) as Arc<dyn crate::OcrEngine>,
        system: Arc::new(MockSystem::new()) as Arc<dyn crate::SystemState>,
        sink: Arc::new(MockSink::new()) as Arc<dyn crate::FrameSink>,
        sealer: Arc::new(MockSealer::new()) as Arc<dyn crate::MediaSealer>,
        config: settings,
        metrics: Arc::clone(&metrics),
    });
    push_one(&pipeline, 10).await;
    assert_eq!(screen.calls(), 0, "{reason:?}");
    assert_eq!(text.calls(), 1, "{reason:?}");
    assert_eq!(pipeline.stats().skipped(reason), 1, "{reason:?}");
    assert_eq!(metrics.snapshot().gate_skips[reason as usize], 1, "{reason:?}");
}

async fn push_one(pipeline: &Pipeline, ts: i64) {
    pipeline.push(Trigger::all(TriggerKind::WindowFocus, ts));
    quiet().await;
    pipeline.settled().await;
}

#[tokio::test(start_paused = true)]
async fn a_rate_limited_trigger_adds_zero_capture_calls() {
    let screen = Arc::new(MockScreen::new(1, 8, 8, 20));
    let text = Arc::new(MockText::new(snapshot("com.example.Notes", &["hello"])));
    let metrics = Arc::new(Metrics::new());
    let mut settings = config();
    settings.min_interval_ms = 60_000;
    let pipeline = Pipeline::start(PipelineParts {
        screen: Arc::clone(&screen) as Arc<dyn crate::ScreenSource>,
        text: Arc::clone(&text) as Arc<dyn crate::TextSource>,
        ocr: Arc::new(MockOcr::new(vec![], Duration::ZERO)) as Arc<dyn crate::OcrEngine>,
        system: Arc::new(MockSystem::new()) as Arc<dyn crate::SystemState>,
        sink: Arc::new(MockSink::new()) as Arc<dyn crate::FrameSink>,
        sealer: Arc::new(MockSealer::new()) as Arc<dyn crate::MediaSealer>,
        config: settings,
        metrics: Arc::clone(&metrics),
    });
    push_one(&pipeline, 1_000).await;
    assert_eq!(screen.calls(), 1);
    // The persisted frame's trigger-to-persist time is in the histogram the
    // governor reads; the rate-limited one below adds nothing.
    assert_eq!(metrics.capture_latency().count(), 1);
    push_one(&pipeline, 1_100).await;
    assert_eq!(metrics.capture_latency().count(), 1);
    assert_eq!(screen.calls(), 1);
    assert_eq!(pipeline.stats().skipped(SkipReason::RateLimited), 1);
    assert_eq!(metrics.snapshot().gate_skips[SkipReason::RateLimited as usize], 1);
}

#[tokio::test(start_paused = true)]
async fn a_failed_insert_deletes_the_media_file() {
    let sink = Arc::new(MockSink::new());
    sink.refuse_next(1);
    let rig = start(
        Arc::new(MockScreen::new(1, 8, 8, 20)),
        Arc::new(MockText::new(snapshot("com.example.Notes", &["visible notes"]))),
        Arc::new(MockOcr::new(vec![], Duration::ZERO)),
        Arc::new(MockSystem::new()),
        &sink,
        config(),
    );
    rig.pipeline.push(Trigger::all(TriggerKind::WindowFocus, 1));
    quiet().await;
    settled_after_ocr(&rig.pipeline).await;
    assert_eq!(sink.accepted(), 0);
    assert_eq!(rig.sealer.frames(), 1);
    assert_eq!(rig.sealer.discarded().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn jpeg_quality_changes_without_a_restart_and_drain_returns() {
    let sink = Arc::new(MockSink::new());
    let rig = start(
        Arc::new(MockScreen::new(1, 8, 8, 20)),
        Arc::new(MockText::new(snapshot("com.example.Notes", &["hello"]))),
        Arc::new(MockOcr::new(vec![], Duration::ZERO)),
        Arc::new(MockSystem::new()),
        &sink,
        config(),
    );
    assert_eq!(rig.pipeline.jpeg_quality(), 40);
    rig.pipeline.set_jpeg_quality(30);
    assert_eq!(rig.pipeline.jpeg_quality(), 30);
    rig.pipeline.set_jpeg_quality(1);
    assert_eq!(rig.pipeline.jpeg_quality(), 30);
    rig.pipeline.set_jpeg_quality(100);
    assert_eq!(rig.pipeline.jpeg_quality(), 95);
    tokio::time::timeout(Duration::from_secs(2), rig.pipeline.drain(Duration::from_secs(5)))
        .await
        .expect("drain");
}

#[tokio::test(start_paused = true)]
async fn a_model_progress_event_reaches_subscribers_and_is_not_a_frame() {
    let rig = start(
        Arc::new(MockScreen::new(1, 8, 8, 20)),
        Arc::new(MockText::new(snapshot("com.example.Notes", &["hello"]))),
        Arc::new(MockOcr::new(Vec::new(), Duration::ZERO)),
        Arc::new(MockSystem::new()),
        &Arc::new(MockSink::new()),
        config(),
    );
    let mut events = rig.pipeline.subscribe();
    let event = aftersight_core::ModelEvent {
        model: aftersight_core::ModelTag::new("silero-vad").expect("tag"),
        phase: aftersight_core::ModelPhase::Downloading,
        done_bytes: 10,
        total_bytes: 20,
    };
    rig.pipeline.publish_model(event);
    assert_eq!(events.recv().await.expect("event"), crate::PipelineEvent::Model { event });
    let stats = rig.pipeline.stats();
    assert_eq!(stats.persisted + stats.skipped_total() + stats.dropped_total(), 0);
}
