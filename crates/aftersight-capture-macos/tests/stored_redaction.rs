//! ADR 0028 end to end, as stored: the capture pipeline, a real database, the
//! real ASM1 sealer and real Vision OCR. Each case renders a fake Stripe key
//! with AppKit, captures it, then decrypts the stored file, decodes the JPEG,
//! checks the pixels where the key was drawn, and runs Vision on the stored
//! image looking for any piece of the key.
//!
//! Cases: OCR-sourced text; accessibility-sourced text on a 1× display, on a
//! Retina 2× display, and on 2× and 1× second displays whose global origin is
//! offset (left of and above the main display, and to its right). The
//! accessibility element frame is given in global points, as macOS reports
//! it, so the pipeline's mapping to pixels is what is under test.

// Drives the real macOS frameworks; there is nothing to run elsewhere.
#![cfg(target_os = "macos")]

use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_capture::{
    AxSnapshot, DbMediaSealer, DbWriterSink, Image, MockOcr, MockSystem, MockText, Monitor,
    NodeFrame, OcrEngine, OcrLevel, Pipeline, PipelineConfig, PipelineParts, RgbaBuffer,
    ScreenRect, ScreenSource, Trigger, TriggerKind,
};
use aftersight_capture_macos::{decode_jpeg, MacOcrEngine};
use aftersight_config::ScrubLevel;
use aftersight_core::{CoreError, FrameId, Metrics, TestClock};
use aftersight_crypto::{decrypt_stream, derive_key, KeyClass, MasterKey};
use aftersight_db::{CaptureDb, DbError, NopMediaCleanup, WriterSecrets};

/// A fake key in Stripe's live-key shape; it is not a real credential.
const KEY: &str = concat!("sk", "_live_", "Q8wFakeAsRedactTest2026x");
const TS: i64 = 1_700_000_000_000;
const BUNDLE: &str = "com.example.Notes";
/// The canvas in points; pixels are this times the scale.
const POINTS: (u32, u32) = (1200, 160);

/// Renders the two lines at `scale` and prints each line's rectangle in
/// top-left pixel coordinates: `invoice x y w h` and `key x y w h`.
const RENDER: &str = r#"
import AppKit

let out = CommandLine.arguments[1]
let key = CommandLine.arguments[2]
let scale = CGFloat(Double(CommandLine.arguments[3])!)
let wide = Int(1200 * scale)
let high = Int(160 * scale)
guard let rep = NSBitmapImageRep(
    bitmapDataPlanes: nil, pixelsWide: wide, pixelsHigh: high,
    bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
    colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0
) else { exit(1) }
NSGraphicsContext.saveGraphicsState()
NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
NSColor.white.setFill()
NSRect(x: 0, y: 0, width: wide, height: high).fill()
let font = NSFont(name: "Menlo", size: 28 * scale) ?? NSFont.systemFont(ofSize: 28 * scale)
let attrs: [NSAttributedString.Key: Any] = [.font: font, .foregroundColor: NSColor.black]
func line(_ name: String, _ text: String, _ x: CGFloat, _ y: CGFloat) {
    let string = NSAttributedString(string: text, attributes: attrs)
    string.draw(at: NSPoint(x: x * scale, y: y * scale))
    let size = string.size()
    let top = CGFloat(high) - (y * scale + size.height)
    print("\(name) \(x * scale) \(top) \(size.width) \(size.height)")
}
line("invoice", "Invoice total 340 EUR", 20, 100)
line("key", "stripe \(key)", 20, 30)
NSGraphicsContext.restoreGraphicsState()
guard let png = rep.representation(using: .png, properties: [:]) else { exit(1) }
try! png.write(to: URL(fileURLWithPath: out))
"#;

/// Vision refuses or starves requests that overlap under a loaded parallel
/// test run; each case holds this for its whole run.
static VISION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A rectangle in top-left pixel coordinates.
#[derive(Clone, Copy, Debug)]
struct PixelBox {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

struct Rendered {
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    invoice: PixelBox,
    key: PixelBox,
}

fn render(dir: &Path, scale: u32) -> Rendered {
    let script = dir.join("render.swift");
    fs::write(&script, RENDER).expect("script");
    let png = dir.join(format!("key@{scale}x.png"));
    let output = Command::new("swift")
        .arg(&script)
        .arg(&png)
        .arg(KEY)
        .arg(scale.to_string())
        .output()
        .expect("swift");
    assert!(output.status.success(), "fixture render failed");
    let printed = String::from_utf8(output.stdout).expect("utf8");
    let rect = |name: &str| -> PixelBox {
        let line = printed.lines().find(|line| line.starts_with(name)).expect("rect line");
        let values: Vec<f64> =
            line.split_whitespace().skip(1).map(|value| value.parse().expect("number")).collect();
        PixelBox { x: values[0], y: values[1], w: values[2], h: values[3] }
    };
    let (rgba, width, height) = rgba_png(&png);
    assert_eq!((width, height), (POINTS.0 * scale, POINTS.1 * scale));
    Rendered { rgba, width, height, invoice: rect("invoice"), key: rect("key") }
}

/// Serves one rendered frame as a display's pixels.
struct RenderedScreen {
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    shown: Option<ScreenRect>,
}

impl ScreenSource for RenderedScreen {
    fn list_monitors(&self) -> Result<Vec<Monitor>, CoreError> {
        Ok(vec![Monitor {
            id: 1,
            name: "fixture".to_owned(),
            width: self.width,
            height: self.height,
        }])
    }

    fn capture(
        &self,
        _monitor_id: i64,
        _deadline: Instant,
        dest: &mut RgbaBuffer,
    ) -> Result<(), CoreError> {
        dest.prepare(self.width, self.height);
        dest.bytes_mut().copy_from_slice(&self.rgba);
        dest.set_shown(self.shown);
        Ok(())
    }
}

struct Store {
    _dir: tempfile::TempDir,
    media: PathBuf,
    db: CaptureDb,
}

fn open_store() -> Store {
    let dir = tempfile::tempdir().expect("temp");
    let media = dir.path().join("media");
    fs::create_dir(&media).expect("media dir");
    let master = MasterKey::generate().expect("os rng");
    let derive = |class| derive_key(&master, class, b"").expect("key class");
    let db = CaptureDb::open(
        dir.path(),
        &derive(KeyClass::Db),
        WriterSecrets {
            media_root: derive(KeyClass::MediaRoot),
            audio_root: derive(KeyClass::AudioRoot),
            audit_key: derive(KeyClass::Audit),
        },
        Arc::new(NopMediaCleanup),
        "0.2.0-test",
        &TestClock::new(TS),
        Arc::new(Metrics::new()),
        1,
    )
    .expect("open");
    Store { _dir: dir, media, db }
}

fn config(ocr_preferred: bool) -> PipelineConfig {
    PipelineConfig {
        min_interval_ms: 0,
        coalesce: Duration::from_millis(300),
        excluded_bundles: Vec::new(),
        excluded_title_globs: Vec::new(),
        ocr_preferred: if ocr_preferred { vec![BUNDLE.to_owned()] } else { Vec::new() },
        skip_private: true,
        pause_on_lock: true,
        enabled: true,
        scrub_level: ScrubLevel::Standard,
        jpeg_quality: 80,
        ax_deadline: Duration::from_millis(300),
        grab_deadline: Duration::from_secs(2),
        ocr_deadline: Duration::from_secs(60),
        scrub_deadline: Duration::from_millis(500),
        encode_deadline: Duration::from_secs(5),
        persist_deadline: Duration::from_secs(10),
    }
}

fn snapshot(nodes: &[&str]) -> AxSnapshot {
    AxSnapshot {
        bundle_id: BUNDLE.to_owned(),
        app_name: "Notes".to_owned(),
        window_title: None,
        url: None,
        text_nodes: nodes.iter().map(|&node| node.to_owned()).collect(),
        contains_secure_field: false,
        is_private_window: false,
        truncated: false,
    }
}

/// What one capture stored, decrypted and decoded.
struct Stored {
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    boxes: Vec<aftersight_db::OcrBoxRow>,
    text: String,
}

/// One stored row: id, ts, media path, text.
type Row = (i64, i64, Option<String>, String);

async fn capture(screen: RenderedScreen, text: MockText, ocr_preferred: bool) -> Stored {
    let (store, metrics, (id, ts, media, text)) = run_pipeline(screen, text, ocr_preferred).await;
    assert!(!text.contains(KEY), "the key is in the stored text");
    let relative = media.expect("the painted image is kept");
    assert_eq!(metrics.snapshot().frames_image_redacted, 1);
    assert_eq!(metrics.snapshot().frames_image_dropped_unmapped, 0);
    let opened = store.db.writer().open_segment_key(ts).await.expect("segment key");
    let file = File::open(store.media.join(&relative)).expect("media file");
    let mut jpeg = Vec::new();
    decrypt_stream(&opened.key, FrameId::from_raw(id), file)
        .expect("decrypt")
        .read_to_end(&mut jpeg)
        .expect("read");
    assert!(jpeg.starts_with(&[0xFF, 0xD8]), "a JPEG");
    let (rgba, width, height) = decode_jpeg(&jpeg).expect("decode");
    let boxes = store.db.reader().frame_boxes(FrameId::from_raw(id)).await.expect("boxes");
    Stored { rgba, width, height, boxes, text }
}

async fn run_pipeline(
    screen: RenderedScreen,
    text: MockText,
    ocr_preferred: bool,
) -> (Store, Arc<Metrics>, Row) {
    let store = open_store();
    let metrics = Arc::new(Metrics::new());
    let sealer = Arc::new(DbMediaSealer::new(store.db.writer().clone(), &store.media));
    let sink = Arc::new(DbWriterSink::new(store.db.writer().clone()));
    let ocr: Arc<dyn OcrEngine> = if ocr_preferred {
        Arc::new(MacOcrEngine::new())
    } else {
        Arc::new(MockOcr::new(vec![], Duration::ZERO))
    };
    let pipeline = Pipeline::start(PipelineParts {
        screen: Arc::new(screen),
        text: Arc::new(text),
        ocr,
        system: Arc::new(MockSystem::new()),
        sink,
        sealer,
        config: config(ocr_preferred),
        metrics: Arc::clone(&metrics),
    });
    pipeline.push(Trigger::all(TriggerKind::WindowFocus, TS));
    tokio::time::sleep(Duration::from_millis(500)).await;
    pipeline.settled().await;
    drop(pipeline);

    let rows = store
        .db
        .reader()
        .read(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT frames.id, frames.ts, frames.media_path, frame_text.text
                     FROM frames JOIN frame_text ON frame_text.frame_id = frames.id",
                )
                .map_err(|_| DbError::Operation)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })
                .map_err(|_| DbError::Operation)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(|_| DbError::Operation)
        })
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1, "one frame stored");
    let row = rows.into_iter().next().expect("row");
    (store, metrics, row)
}

fn media_files(root: &Path) -> usize {
    fs::read_dir(root).map_or(0, |entries| {
        entries
            .flatten()
            .map(|entry| {
                let path = entry.path();
                if path.is_dir() {
                    media_files(&path)
                } else {
                    1
                }
            })
            .sum()
    })
}

/// Pixel statistics over `area` (in rendered pixels) of the stored image.
struct Area {
    pixels: usize,
    distinct: usize,
    max_channel: u8,
}

fn area(stored: &Stored, rendered: &Rendered, area: PixelBox) -> Area {
    let sx = f64::from(stored.width) / f64::from(rendered.width);
    let sy = f64::from(stored.height) / f64::from(rendered.height);
    let to_px = |value: f64, scale: f64, limit: u32| -> u32 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let px = (value * scale).round().max(0.0) as u32;
        px.min(limit)
    };
    let (x0, x1) = (to_px(area.x, sx, stored.width), to_px(area.x + area.w, sx, stored.width));
    let (y0, y1) = (to_px(area.y, sy, stored.height), to_px(area.y + area.h, sy, stored.height));
    let mut seen = std::collections::HashSet::new();
    let mut max_channel = 0;
    let mut pixels = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let at = usize::try_from((y * stored.width + x) * 4).expect("index");
            let pixel = [stored.rgba[at], stored.rgba[at + 1], stored.rgba[at + 2]];
            max_channel = max_channel.max(pixel[0]).max(pixel[1]).max(pixel[2]);
            seen.insert(pixel);
            pixels += 1;
        }
    }
    Area { pixels, distinct: seen.len(), max_channel }
}

/// The dark (glyph) pixels of the key line in the original render, as found
/// in the stored image: how many are still dark-on-light text, i.e. not the
/// fill. Returns (glyph pixels, glyph pixels whose stored value differs from
/// the fill by more than JPEG noise).
fn key_glyphs_left(stored: &Stored, rendered: &Rendered) -> (usize, usize) {
    assert_eq!((stored.width, stored.height), (rendered.width, rendered.height), "no downscale");
    let mut glyphs = 0;
    let mut visible = 0;
    for (index, pixel) in rendered.rgba.as_chunks::<4>().0.iter().enumerate() {
        let x = f64::from(u32::try_from(index).expect("index") % rendered.width);
        let y = f64::from(u32::try_from(index).expect("index") / rendered.width);
        let key = rendered.key;
        let inside = x >= key.x && x < key.x + key.w && y >= key.y && y < key.y + key.h;
        if !inside || pixel[0] > 128 {
            continue;
        }
        glyphs += 1;
        let at = index * 4;
        if stored.rgba[at..at + 3].iter().any(|&channel| channel > 40) {
            visible += 1;
        }
    }
    (glyphs, visible)
}

fn white_share(stored: &Stored, rendered: &Rendered, area: PixelBox) -> f64 {
    let mut white = 0_u32;
    let mut all = 0_u32;
    for (index, _) in rendered.rgba.as_chunks::<4>().0.iter().enumerate() {
        let x = f64::from(u32::try_from(index).expect("index") % rendered.width);
        let y = f64::from(u32::try_from(index).expect("index") / rendered.width);
        if x >= area.x && x < area.x + area.w && y >= area.y && y < area.y + area.h {
            all += 1;
            if stored.rgba[index * 4] > 200 {
                white += 1;
            }
        }
    }
    f64::from(white) / f64::from(all.max(1))
}

/// Vision on the stored image: no 8-character piece of the key, and the
/// clean line still reads.
fn assert_key_unreadable(stored: &Stored, case: &str) {
    let blocks = MacOcrEngine::new()
        .recognize(
            Image { rgba: &stored.rgba, width: stored.width, height: stored.height },
            OcrLevel::Accurate,
            Instant::now() + Duration::from_secs(90),
        )
        .expect("ocr");
    let text: String = blocks.iter().map(|block| block.text.as_str()).collect::<Vec<_>>().join(" ");
    let squashed: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(!squashed.contains("sk_live"), "{case}: the key prefix is readable");
    for window in KEY.as_bytes().windows(8) {
        let piece = std::str::from_utf8(window).expect("ascii");
        assert!(!squashed.contains(piece), "{case}: a piece of the key is readable");
    }
    assert!(text.contains("Invoice"), "{case}: the clean line no longer reads");
}

fn rgba_png(path: &Path) -> (Vec<u8>, u32, u32) {
    let file = BufReader::new(File::open(path).expect("png"));
    let mut reader = png::Decoder::new(file).read_info().expect("png header");
    let mut buffer = vec![0_u8; reader.output_buffer_size().expect("png size")];
    let info = reader.next_frame(&mut buffer).expect("png frame");
    let bytes = &buffer[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => bytes.chunks(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        other => panic!("fixture png is {other:?}"),
    };
    (rgba, info.width, info.height)
}

/// Item 1: OCR-sourced text, real Vision in the pipeline, stored image read back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ocr_frame_stores_the_key_painted_solid_and_unreadable() {
    let _vision = VISION.lock().await;
    let dir = tempfile::tempdir().expect("dir");
    let rendered = render(dir.path(), 2);
    let screen = RenderedScreen {
        rgba: rendered.rgba.clone(),
        width: rendered.width,
        height: rendered.height,
        shown: None,
    };
    let stored = capture(screen, MockText::new(snapshot(&[])), true).await;
    assert!(
        stored.text.contains("[REDACTED:STRIPEKEY]"),
        "Vision read the key and it was scrubbed"
    );
    let redacted: Vec<_> = stored.boxes.iter().filter(|row| row.redacted).collect();
    assert!(!redacted.is_empty(), "a redacted box is stored");
    for row in &redacted {
        // The stored (unpadded) box, in stored pixels.
        let inside = PixelBox {
            x: row.x * f64::from(rendered.width),
            y: row.y * f64::from(rendered.height),
            w: row.w * f64::from(rendered.width),
            h: row.h * f64::from(rendered.height),
        };
        let stats = area(&stored, &rendered, inside);
        eprintln!(
            "OCR box {:.0}x{:.0} px: {} pixels, {} distinct values, max channel {}",
            inside.w, inside.h, stats.pixels, stats.distinct, stats.max_channel
        );
        assert!(stats.pixels > 0);
        assert_eq!(stats.distinct, 1, "every pixel in the stored box is identical");
        assert_eq!(stats.max_channel, 0, "and it is the fill");
    }
    let (glyphs, visible) = key_glyphs_left(&stored, &rendered);
    assert!(glyphs > 500, "the fixture drew the key");
    assert_eq!(visible, 0, "{visible} of {glyphs} key glyph pixels survive");
    assert_key_unreadable(&stored, "ocr");
}

/// Item 2: accessibility text whose element frame is in global points.
async fn ax_case(scale: u32, origin: (f64, f64)) {
    let _vision = VISION.lock().await;
    let case = format!("{scale}x display at ({}, {})", origin.0, origin.1);
    let dir = tempfile::tempdir().expect("dir");
    let rendered = render(dir.path(), scale);
    let points = f64::from(scale);
    let shown = ScreenRect {
        x: origin.0,
        y: origin.1,
        width: f64::from(POINTS.0),
        height: f64::from(POINTS.1),
    };
    let element = |pixels: PixelBox| ScreenRect {
        x: origin.0 + pixels.x / points,
        y: origin.1 + pixels.y / points,
        width: pixels.w / points,
        height: pixels.h / points,
    };
    let key_line = format!("stripe {KEY}");
    let text = MockText::new(snapshot(&["Invoice total 340 EUR", &key_line]));
    text.set_frames(vec![
        NodeFrame { node: 0, rect: element(rendered.invoice) },
        NodeFrame { node: 1, rect: element(rendered.key) },
    ]);
    let screen = RenderedScreen {
        rgba: rendered.rgba.clone(),
        width: rendered.width,
        height: rendered.height,
        shown: Some(shown),
    };
    let stored = capture(screen, text, false).await;
    assert!(stored.text.contains("[REDACTED:STRIPEKEY]"), "{case}");
    let redacted: Vec<_> = stored.boxes.iter().filter(|row| row.redacted).collect();
    assert_eq!(redacted.len(), 1, "{case}: the key element's box is stored");
    // The stored box is the element, normalized to the display.
    let expect = rendered.key;
    let row = redacted[0];
    let tolerance = 1.0 / f64::from(rendered.width);
    assert!((row.x - expect.x / f64::from(rendered.width)).abs() < tolerance, "{case}: x");
    assert!((row.y - expect.y / f64::from(rendered.height)).abs() < tolerance * 8.0, "{case}: y");
    assert!((row.w - expect.w / f64::from(rendered.width)).abs() < tolerance, "{case}: w");

    let stats = area(&stored, &rendered, rendered.key);
    eprintln!(
        "{case}: key element {:.0}x{:.0} px: {} pixels, {} distinct, max channel {}",
        expect.w, expect.h, stats.pixels, stats.distinct, stats.max_channel
    );
    assert_eq!(stats.distinct, 1, "{case}: every pixel over the key element is identical");
    assert_eq!(stats.max_channel, 0, "{case}: and it is the fill");
    let (glyphs, visible) = key_glyphs_left(&stored, &rendered);
    assert!(glyphs > 200, "{case}: the fixture drew the key");
    assert_eq!(visible, 0, "{case}: {visible} of {glyphs} key glyph pixels survive");
    let clean = white_share(&stored, &rendered, rendered.invoice);
    assert!(clean > 0.5, "{case}: the clean line was painted too ({clean:.2} white)");
    assert_key_unreadable(&stored, &case);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ax_frame_on_a_1x_main_display() {
    ax_case(1, (0.0, 0.0)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ax_frame_on_a_retina_2x_main_display() {
    ax_case(2, (0.0, 0.0)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ax_frame_on_a_2x_second_display_left_of_and_above_the_main_one() {
    ax_case(2, (-1200.0, -300.0)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ax_frame_on_a_1x_second_display_to_the_right() {
    ax_case(1, (1512.0, 182.0)).await;
}

/// Item 3: a hit the pipeline cannot place on the image keeps text only.
/// Injected three ways on the accessibility path: no element frame, no
/// display geometry, a zero-width element frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unplaceable_hit_stores_no_image_and_counts_it() {
    let dir = tempfile::tempdir().expect("dir");
    let rendered = render(dir.path(), 1);
    let key_line = format!("stripe {KEY}");
    let display = ScreenRect { x: 0.0, y: 0.0, width: 1200.0, height: 160.0 };
    let key_rect = ScreenRect { x: 20.0, y: 97.0, width: 657.0, height: 33.0 };
    let degenerate = ScreenRect { width: 0.0, ..key_rect };
    for (case, shown, frames) in [
        ("no element frame", Some(display), vec![]),
        ("no display geometry", None, vec![NodeFrame { node: 1, rect: key_rect }]),
        ("zero-width frame", Some(display), vec![NodeFrame { node: 1, rect: degenerate }]),
    ] {
        let text = MockText::new(snapshot(&["Invoice total 340 EUR", &key_line]));
        text.set_frames(frames);
        let screen = RenderedScreen {
            rgba: rendered.rgba.clone(),
            width: rendered.width,
            height: rendered.height,
            shown,
        };
        let (store, metrics, (_, _, media, stored_text)) = run_pipeline(screen, text, false).await;
        assert!(stored_text.contains("[REDACTED:STRIPEKEY]"), "{case}: the text is kept, scrubbed");
        assert!(media.is_none(), "{case}: media_path is NULL");
        assert_eq!(media_files(&store.media), 0, "{case}: no file in the media directory");
        let counters = metrics.snapshot();
        assert_eq!(counters.frames_image_dropped_unmapped, 1, "{case}: counted");
        assert_eq!(counters.frames_image_redacted, 0, "{case}");
        eprintln!("{case}: media_path NULL, 0 files, frames_image_dropped_unmapped = 1");
    }
}
