//! ADR 0028 against real Vision OCR: a rendered fake Stripe key is boxed,
//! painted solid, and cannot be read back from the painted pixels.

// Drives the real macOS frameworks; there is nothing to run elsewhere.
#![cfg(target_os = "macos")]

use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use aftersight_capture::{hit_nodes, place_block, Image, OcrEngine, OcrLevel, Placement};
use aftersight_capture_macos::MacOcrEngine;
use aftersight_config::ScrubLevel;
use aftersight_scrub::{RegionRedactor, REDACTION_FILL};

/// A fake test-mode-shaped key; it is not a real credential.
const KEY: &str = concat!("sk", "_live_", "Q8wFakeAsRedactTest2026x");

const RENDER: &str = r#"
import AppKit

let out = CommandLine.arguments[1]
let key = CommandLine.arguments[2]
let pixelsWide = 2400
let pixelsHigh = 320
guard let rep = NSBitmapImageRep(
    bitmapDataPlanes: nil, pixelsWide: pixelsWide, pixelsHigh: pixelsHigh,
    bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
    colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0
) else { exit(1) }
NSGraphicsContext.saveGraphicsState()
NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
NSColor.white.setFill()
NSRect(x: 0, y: 0, width: pixelsWide, height: pixelsHigh).fill()
let font = NSFont(name: "Menlo", size: 56) ?? NSFont.systemFont(ofSize: 56)
let attrs: [NSAttributedString.Key: Any] = [.font: font, .foregroundColor: NSColor.black]
NSAttributedString(string: "Invoice total 340 EUR", attributes: attrs).draw(at: NSPoint(x: 40, y: 200))
NSAttributedString(string: "stripe \(key)", attributes: attrs).draw(at: NSPoint(x: 40, y: 60))
NSGraphicsContext.restoreGraphicsState()
guard let png = rep.representation(using: .png, properties: [:]) else { exit(1) }
try! png.write(to: URL(fileURLWithPath: out))
"#;

#[test]
fn a_rendered_stripe_key_is_painted_solid_and_unreadable() {
    let dir = tempfile::tempdir().expect("dir");
    let script = dir.path().join("render.swift");
    let png = dir.path().join("key.png");
    std::fs::write(&script, RENDER).expect("script");
    let rendered = Command::new("swift").arg(&script).arg(&png).arg(KEY).status().expect("swift");
    assert!(rendered.success(), "fixture render failed");
    let (mut rgba, width, height) = rgba_png(&png);
    let engine = MacOcrEngine::new();

    let blocks = recognize(&engine, &rgba, width, height);
    let texts: Vec<String> = blocks.iter().map(|block| block.text.clone()).collect();
    let hits = hit_nodes(&texts, ScrubLevel::Standard);
    assert!(!hits.is_empty(), "the scrubber found the key in OCR text: {} blocks", texts.len());
    let regions: Vec<_> = hits
        .iter()
        .map(|&index| match place_block(&blocks[index]) {
            Placement::Paint(region) => region,
            other => panic!("Vision gave block {index} no usable box: {other:?}"),
        })
        .collect();

    let rects = RegionRedactor.paint(&mut rgba, width, height, &regions).expect("paint");
    // Every pixel of every padded box is the same opaque fill.
    for rect in &rects {
        for y in rect.y0..rect.y1 {
            for x in rect.x0..rect.x1 {
                let at = usize::try_from((y * width + x) * 4).expect("index");
                assert_eq!(rgba[at..at + 4], REDACTION_FILL, "({x}, {y}) is not the fill");
            }
        }
    }

    let after = recognize(&engine, &rgba, width, height);
    let text: String = after.iter().map(|block| block.text.as_str()).collect::<Vec<_>>().join(" ");
    let squashed: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(!squashed.contains("sk_live"), "the key prefix is readable after painting");
    for window in KEY.as_bytes().windows(8) {
        let piece = std::str::from_utf8(window).expect("ascii");
        assert!(!squashed.contains(piece), "a piece of the key is readable after painting");
    }
    assert!(text.contains("Invoice"), "the clean line is still readable");
}

fn recognize(
    engine: &MacOcrEngine,
    rgba: &[u8],
    width: u32,
    height: u32,
) -> Vec<aftersight_capture::TextBlock> {
    engine
        .recognize(
            Image { rgba, width, height },
            OcrLevel::Accurate,
            Instant::now() + Duration::from_secs(90),
        )
        .expect("ocr")
}

fn rgba_png(path: &Path) -> (Vec<u8>, u32, u32) {
    let file = BufReader::new(File::open(path).expect("png"));
    let decoder = png::Decoder::new(file);
    let mut reader = decoder.read_info().expect("png header");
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
