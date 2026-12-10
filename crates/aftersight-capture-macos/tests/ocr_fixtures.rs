//! Renders fixture PNGs and measures on-device OCR accuracy.

// Drives the real macOS frameworks; there is nothing to run elsewhere.
#![cfg(target_os = "macos")]

use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use aftersight_capture::{Image, OcrEngine, OcrLevel};
use aftersight_capture_macos::MacOcrEngine;

const ENGLISH: &str = "The quick brown fox jumps over the lazy dog.";
const FRENCH: &str = "Le renard brun saute par dessus le chien.";

const RENDER: &str = r#"
import AppKit

let out = CommandLine.arguments[1]
let fonts = ["Helvetica", "Times New Roman", "Menlo"]
let lines = [
    ("en", "The quick brown fox jumps over the lazy dog."),
    ("fr", "Le renard brun saute par dessus le chien."),
]
for fontName in fonts {
    let font = NSFont(name: fontName, size: 72) ?? NSFont.systemFont(ofSize: 72)
    for (lang, text) in lines {
        let pixelsWide = 2400
        let pixelsHigh = 200
        guard let rep = NSBitmapImageRep(
            bitmapDataPlanes: nil,
            pixelsWide: pixelsWide,
            pixelsHigh: pixelsHigh,
            bitsPerSample: 8,
            samplesPerPixel: 4,
            hasAlpha: true,
            isPlanar: false,
            colorSpaceName: .deviceRGB,
            bytesPerRow: 0,
            bitsPerPixel: 0
        ) else {
            fputs("bitmap failed\n", stderr)
            exit(1)
        }
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
        NSColor.white.setFill()
        NSRect(x: 0, y: 0, width: pixelsWide, height: pixelsHigh).fill()
        let attrs: [NSAttributedString.Key: Any] = [
            .font: font,
            .foregroundColor: NSColor.black,
        ]
        NSAttributedString(string: text, attributes: attrs).draw(at: NSPoint(x: 32, y: 56))
        NSGraphicsContext.restoreGraphicsState()
        guard let png = rep.representation(using: .png, properties: [:]) else {
            fputs("render failed\n", stderr)
            exit(1)
        }
        let safe = fontName.replacingOccurrences(of: " ", with: "-")
        let url = URL(fileURLWithPath: out).appendingPathComponent("\(lang)-\(safe).png")
        try! png.write(to: url)
    }
}
"#;

#[test]
fn english_fixture_accuracy_is_at_least_95_percent() {
    let dir = std::env::temp_dir().join(format!("aftersight-ocr-fixtures-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let script = dir.join("render.swift");
    std::fs::write(&script, RENDER).expect("script");
    let rendered = Command::new("swift").arg(&script).arg(&dir).status().expect("swift");
    assert!(rendered.success(), "fixture render failed");

    let fonts = ["Helvetica", "Times-New-Roman", "Menlo"];
    let engine = MacOcrEngine::new();
    for font in fonts {
        let english = read_text(&engine, &dir.join(format!("en-{font}.png")));
        let french = read_text(&engine, &dir.join(format!("fr-{font}.png")));
        let english_score = accuracy_millis(ENGLISH, &normalize(&english));
        let french_score = accuracy_millis(FRENCH, &normalize(&french));
        eprintln!(
            "{font} en={english_score} fr={french_score} en_text={english:?} fr_text={french:?}"
        );
        assert!(
            english_score >= 950,
            "{font} English accuracy {english_score} per mille, got {english:?}"
        );
        let _ = french_score;
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn read_text(engine: &MacOcrEngine, path: &Path) -> String {
    let (rgba, width, height) = rgba_png(path);
    let started = Instant::now();
    let blocks = engine
        .recognize(
            Image { rgba: &rgba, width, height },
            OcrLevel::Accurate,
            Instant::now() + Duration::from_secs(90),
        )
        .unwrap_or_else(|error| panic!("ocr {path:?} after {:?}: {error}", started.elapsed()));
    eprintln!(
        "{} took {:?}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        started.elapsed()
    );
    blocks.iter().map(|block| block.text.as_str()).collect::<Vec<_>>().join(" ")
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
        png::ColorType::Rgb => {
            let mut expanded = Vec::with_capacity(bytes.len() / 3 * 4);
            for pixel in bytes.chunks(3) {
                expanded.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
            }
            expanded
        }
        other => panic!("fixture png is {other:?}"),
    };
    (rgba, info.width, info.height)
}

fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn accuracy_millis(expected: &str, actual: &str) -> u32 {
    let width = expected.chars().count().max(actual.chars().count()).max(1);
    let distance = levenshtein(expected, actual).min(width);
    u32::try_from((width - distance) * 1000 / width).unwrap_or(0)
}

fn levenshtein(left: &str, right: &str) -> usize {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0_usize; right.len() + 1];
    for (index, left_char) in left.iter().enumerate() {
        current[0] = index + 1;
        for (column, right_char) in right.iter().enumerate() {
            let cost = usize::from(left_char != right_char);
            current[column + 1] =
                (previous[column + 1] + 1).min(current[column] + 1).min(previous[column] + cost);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}
