//! Where redacted text sits on the captured image (ADR 0028).
//!
//! Text reaches the scrubber as one string joined from units: OCR blocks or
//! accessibility text entries. [`plan`] maps each scrubber span back to the
//! units it touches and returns the boxes to paint. A span on a unit without
//! a usable box makes the whole image unmapped: the frame is then stored as
//! text only. When in doubt the image is dropped, never kept unpainted.

use std::ops::Range;

use aftersight_config::ScrubLevel;
use aftersight_db::OcrBoxWrite;
use aftersight_scrub::{replace_spans, scrub, NormalizedBox, Scrubbed, Span};

/// Most accessibility nodes whose frame is read for one walk.
pub const MAX_LOCATED_NODES: usize = 200;

/// Most `ocr_boxes` rows stored for one frame. Redacted boxes are kept first.
pub const MAX_STORED_BOXES: usize = 1_000;

const JOIN_MAX_CHARS: usize = 100_000;

/// A rectangle in global screen points: the coordinate space shared by
/// `CGDisplayBounds`, `SCDisplay.frame` and `AXPosition`/`AXSize`. The
/// origin is the top left of the main display, `y` grows downward, and
/// another display can sit at negative coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenRect {
    /// Left edge, points.
    pub x: f64,
    /// Top edge, points.
    pub y: f64,
    /// Width, points.
    pub width: f64,
    /// Height, points.
    pub height: f64,
}

impl ScreenRect {
    fn valid(&self) -> bool {
        [self.x, self.y, self.width, self.height].iter().all(|v| v.is_finite())
            && self.width > 0.0
            && self.height > 0.0
    }
}

/// The screen frame of one accessibility text entry: `node` indexes
/// [`crate::AxSnapshot::text_nodes`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NodeFrame {
    /// Index into `text_nodes`.
    pub node: usize,
    /// Where the element was drawn, in global points.
    pub rect: ScreenRect,
}

/// A snapshot plus the frames of its text entries that held a scrubber hit.
#[derive(Clone, Debug)]
pub struct LocatedText {
    /// What the walk read.
    pub snapshot: crate::AxSnapshot,
    /// Frames of hit entries, at most [`MAX_LOCATED_NODES`] elements.
    pub frames: Vec<NodeFrame>,
}

/// Where one unit of text sits on the image.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Placement {
    /// Inside the image, normalized to it.
    Paint(NormalizedBox),
    /// Entirely outside the captured area. Nothing to paint.
    Offscreen,
    /// No usable box. A hit here makes the image unmapped.
    Missing,
}

/// Maps `rect` onto an image that shows `shown`, both in global points.
///
/// The result is normalized to the image, so the display's backing scale
/// (Retina 2×) and the encoder's downscale cancel out: pixels are
/// `normalized × image size` whatever the scale. Display and window offsets,
/// negative ones included, are removed by subtracting `shown`'s origin.
#[must_use]
pub fn place_rect(rect: ScreenRect, shown: Option<ScreenRect>) -> Placement {
    let Some(shown) = shown.filter(ScreenRect::valid) else {
        return Placement::Missing;
    };
    if !rect.valid() {
        return Placement::Missing;
    }
    let x = (rect.x - shown.x) / shown.width;
    let y = (rect.y - shown.y) / shown.height;
    let width = rect.width / shown.width;
    let height = rect.height / shown.height;
    if x >= 1.0 || y >= 1.0 || x + width <= 0.0 || y + height <= 0.0 {
        return Placement::Offscreen;
    }
    #[allow(clippy::cast_possible_truncation)] // a ratio near 0..1, well inside f32
    let normalized =
        NormalizedBox { x: x as f32, y: y as f32, width: width as f32, height: height as f32 };
    if normalized.usable() {
        Placement::Paint(normalized)
    } else {
        Placement::Missing
    }
}

/// An OCR block's own box, normalized with a top-left origin.
#[must_use]
pub fn place_block(block: &crate::TextBlock) -> Placement {
    let normalized =
        NormalizedBox { x: block.x, y: block.y, width: block.width, height: block.height };
    if normalized.usable() {
        Placement::Paint(normalized)
    } else {
        Placement::Missing
    }
}

/// [`crate::join_text`] plus the byte range each entry occupies in the
/// result. An entry cut by the 100,000-character cap gets the part kept.
#[must_use]
pub fn join_with_ranges(nodes: &[String]) -> (String, Vec<Range<usize>>) {
    let mut out = String::new();
    let mut ranges = Vec::with_capacity(nodes.len());
    let mut chars = 0_usize;
    for (index, node) in nodes.iter().enumerate() {
        if index > 0 && chars < JOIN_MAX_CHARS {
            out.push('\n');
            chars += 1;
        }
        let start = out.len();
        for ch in node.chars() {
            if chars >= JOIN_MAX_CHARS {
                break;
            }
            out.push(ch);
            chars += 1;
        }
        ranges.push(start..out.len());
    }
    (out, ranges)
}

/// Indexes of `nodes` that the scrubber would redact, at `level`.
///
/// The accessibility walk calls this to choose which element frames to read.
#[must_use]
pub fn hit_nodes(nodes: &[String], level: ScrubLevel) -> Vec<usize> {
    let (text, ranges) = join_with_ranges(nodes);
    let scrubbed = scrub(&text, level);
    let mut hits: Vec<usize> = ranges
        .iter()
        .enumerate()
        .filter(|(_, range)| scrubbed.spans.iter().any(|span| overlaps(span, range)))
        .map(|(index, _)| index)
        .collect();
    hits.dedup();
    hits
}

/// One unit of the joined text and where it sits on the image.
#[derive(Clone, Debug)]
pub(crate) struct Unit {
    pub(crate) range: Range<usize>,
    pub(crate) placement: Placement,
}

/// What [`plan`] decided for one frame's image.
#[derive(Debug, Default)]
pub(crate) struct Redaction {
    /// Boxes to paint before encoding.
    pub(crate) regions: Vec<NormalizedBox>,
    /// Rows for `ocr_boxes`: scrubbed text only.
    pub(crate) boxes: Vec<OcrBoxWrite>,
    /// A span could not be placed. Store the frame without its image.
    pub(crate) unmapped: bool,
}

/// Maps the spans of `scrubbed` (the result of scrubbing `text`) onto
/// `units`.
///
/// `keep_clean` stores boxes of units without a hit too (OCR); otherwise
/// only redacted boxes are stored (accessibility).
pub(crate) fn plan(text: &str, units: &[Unit], scrubbed: &Scrubbed, keep_clean: bool) -> Redaction {
    // The scrubber repeats its pass when a replacement exposes a new match.
    // Such a redaction has no span, so neither a region nor a per-box text
    // can be trusted: drop the image and store no boxes.
    if !scrubbed.spans.is_empty() && replace_spans(text, &scrubbed.spans) != scrubbed.text {
        return Redaction { unmapped: true, ..Redaction::default() };
    }
    let mut redaction = Redaction::default();
    let mut covered = vec![false; scrubbed.spans.len()];
    for unit in units {
        let local: Vec<Span> = scrubbed
            .spans
            .iter()
            .enumerate()
            .filter(|(_, span)| overlaps(span, &unit.range))
            .map(|(index, span)| {
                covered[index] = true;
                Span {
                    start: span.start.max(unit.range.start) - unit.range.start,
                    end: span.end.min(unit.range.end) - unit.range.start,
                    label: span.label,
                }
            })
            .collect();
        let hit = !local.is_empty();
        match unit.placement {
            Placement::Missing if hit => redaction.unmapped = true,
            Placement::Paint(region) if hit || keep_clean => {
                let piece = text.get(unit.range.clone()).unwrap_or("");
                let row = OcrBoxWrite {
                    x: region.x,
                    y: region.y,
                    w: region.width,
                    h: region.height,
                    text: replace_spans(piece, &local),
                    redacted: hit,
                };
                if hit {
                    redaction.regions.push(region);
                }
                redaction.boxes.push(row);
            }
            Placement::Paint(_) | Placement::Offscreen | Placement::Missing => {}
        }
    }
    // A span that touches no unit lies on separators only; any visible text
    // in it means the units do not cover the text, so it is unplaced.
    for (index, span) in scrubbed.spans.iter().enumerate() {
        let visible = text.get(span.start..span.end).is_some_and(|s| !s.trim().is_empty());
        if !covered[index] && visible {
            redaction.unmapped = true;
        }
    }
    if redaction.unmapped {
        redaction.regions.clear();
    }
    cap_boxes(&mut redaction.boxes);
    redaction
}

/// Keeps at most [`MAX_STORED_BOXES`] rows in reading order: every redacted
/// row first (up to the cap), then the earliest clean rows that fit.
fn cap_boxes(boxes: &mut Vec<OcrBoxWrite>) {
    if boxes.len() <= MAX_STORED_BOXES {
        return;
    }
    let redacted = boxes.iter().filter(|row| row.redacted).count().min(MAX_STORED_BOXES);
    let mut clean_room = MAX_STORED_BOXES - redacted;
    let mut redacted_room = redacted;
    boxes.retain(|row| {
        let room = if row.redacted { &mut redacted_room } else { &mut clean_room };
        if *room == 0 {
            return false;
        }
        *room -= 1;
        true
    });
}

/// What the image-redaction backfill does with one stored Phase 0 image.
#[derive(Debug)]
pub enum StoredImage {
    /// No hit: keep the file as it is.
    Keep {
        /// `ocr_boxes` rows.
        boxes: Vec<OcrBoxWrite>,
    },
    /// Hits were painted over: replace the file with this JPEG.
    Replace {
        /// The painted frame, metadata-free.
        jpeg: Vec<u8>,
        /// `ocr_boxes` rows.
        boxes: Vec<OcrBoxWrite>,
    },
    /// A hit could not be placed on the image: delete the file.
    Drop {
        /// `ocr_boxes` rows, scrubbed.
        boxes: Vec<OcrBoxWrite>,
    },
}

/// Decides and applies region redaction for one stored image (ADR 0028).
///
/// `rgba` is the decoded image and `blocks` its OCR. `stored_redactions` is
/// the frame row's `redaction_count`: spans the text scrubber removed when
/// the frame was captured, from its text, title or URL. OCR that places fewer
/// spans than that cannot account for every secret the row says was there,
/// so the image is dropped.
///
/// # Errors
///
/// The image could not be encoded after painting.
pub fn redact_stored_image(
    rgba: &[u8],
    width: u32,
    height: u32,
    blocks: &[crate::TextBlock],
    level: ScrubLevel,
    stored_redactions: i64,
    quality: u8,
) -> Result<StoredImage, aftersight_core::CoreError> {
    let nodes: Vec<String> = blocks.iter().map(|block| block.text.clone()).collect();
    let (text, ranges) = join_with_ranges(&nodes);
    let units: Vec<Unit> = ranges
        .into_iter()
        .zip(blocks)
        .map(|(range, block)| Unit { range, placement: place_block(block) })
        .collect();
    let scrubbed = scrub(&text, level);
    let redaction = plan(&text, &units, &scrubbed, true);
    let found = i64::try_from(scrubbed.spans.len()).unwrap_or(i64::MAX);
    if redaction.unmapped || found < stored_redactions {
        return Ok(StoredImage::Drop { boxes: redaction.boxes });
    }
    if redaction.regions.is_empty() {
        return Ok(StoredImage::Keep { boxes: redaction.boxes });
    }
    match paint_encode(rgba, width, height, &redaction.regions, quality)? {
        Some(jpeg) => Ok(StoredImage::Replace { jpeg, boxes: redaction.boxes }),
        None => Ok(StoredImage::Drop { boxes: redaction.boxes }),
    }
}

/// Paints `regions` on a stored image and encodes it again: the resume step
/// for a frame the backfill staged (ADR 0028). The regions come from the
/// frame's stored redacted boxes; painting them on an image that already has
/// them gives the same pixels, so it does not matter whether the file was
/// replaced before the stop.
///
/// # Errors
/// A buffer that does not match `width` and `height`, a box the painter
/// refuses, or an encoder failure.
pub fn repaint_stored_image(
    rgba: &[u8],
    width: u32,
    height: u32,
    regions: &[NormalizedBox],
    quality: u8,
) -> Result<Vec<u8>, aftersight_core::CoreError> {
    paint_encode(rgba, width, height, regions, quality)?
        .ok_or_else(crate::CaptureError::backend_error)
}

/// `None` when the painter refuses a box.
fn paint_encode(
    rgba: &[u8],
    width: u32,
    height: u32,
    regions: &[NormalizedBox],
    quality: u8,
) -> Result<Option<Vec<u8>>, aftersight_core::CoreError> {
    let mut buffer = crate::RgbaBuffer::new();
    buffer.prepare(width, height);
    if buffer.bytes().len() != rgba.len() {
        return Err(crate::CaptureError::backend_error());
    }
    buffer.bytes_mut().copy_from_slice(rgba);
    if aftersight_scrub::RegionRedactor.paint(buffer.bytes_mut(), width, height, regions).is_err() {
        return Ok(None);
    }
    let mut jpeg = Vec::new();
    crate::encode::encode_jpeg_into(&buffer, quality, &mut jpeg)?;
    Ok(Some(jpeg))
}

fn overlaps(span: &Span, range: &Range<usize>) -> bool {
    span.start < range.end && span.end > range.start
}

#[cfg(test)]
mod tests {
    use aftersight_config::ScrubLevel;
    use aftersight_scrub::{replace_spans, scrub, Label, NormalizedBox, Scrubbed, Span};

    use super::{hit_nodes, join_with_ranges, place_rect, plan, Placement, ScreenRect, Unit};

    const KEY: &str = concat!("sk", "_live_", "Q8wFakeAsRedactTest2026x");

    fn rect(x: f64, y: f64, width: f64, height: f64) -> ScreenRect {
        ScreenRect { x, y, width, height }
    }

    /// `got` covers the padded `want` exactly as the painter widens it: f32
    /// rounding may grow an edge by one pixel, then each edge moves outward
    /// to the 16 px grid (`REDACTION_ALIGN_PX`), and no further.
    fn covers(got: aftersight_scrub::PixelRect, want: (u32, u32, u32, u32)) {
        let grid = aftersight_scrub::REDACTION_ALIGN_PX;
        let down = |v: u32| v / grid * grid;
        let up = |v: u32| v.div_ceil(grid) * grid;
        let low = |got: u32, want: u32| got == down(want) || got == down(want.saturating_sub(1));
        let high = |got: u32, want: u32| got >= want && got <= up(want + 1);
        let ok = low(got.x0, want.0)
            && low(got.y0, want.1)
            && high(got.x1, want.2)
            && high(got.y1, want.3);
        assert!(ok, "{got:?} does not tightly cover {want:?}");
    }

    fn paint(placement: Placement) -> NormalizedBox {
        match placement {
            Placement::Paint(region) => region,
            other => panic!("expected a region, got {other:?}"),
        }
    }

    #[test]
    fn join_ranges_match_join_text() {
        let nodes = vec!["héllo".to_owned(), String::new(), "wörld".to_owned()];
        let (text, ranges) = join_with_ranges(&nodes);
        assert_eq!(text, crate::join_text(&nodes));
        assert_eq!(&text[ranges[0].clone()], "héllo");
        assert_eq!(ranges[1].len(), 0);
        assert_eq!(&text[ranges[2].clone()], "wörld");
        let long = vec!["a".repeat(99_999), "bcd".to_owned()];
        let (text, ranges) = join_with_ranges(&long);
        assert_eq!(text, crate::join_text(&long));
        assert_eq!(&text[ranges[1].clone()], "", "the cap cut the second entry");
    }

    #[test]
    fn retina_display_maps_points_to_pixels_through_the_image_size() {
        // A 1440 × 900 pt display captured at 2× is 2880 × 1800 px.
        let display = rect(0.0, 0.0, 1440.0, 900.0);
        let region = paint(place_rect(rect(100.0, 50.0, 200.0, 20.0), Some(display)));
        let px = aftersight_scrub::RegionRedactor::pixel_rect(&region, 2880, 1800).expect("px");
        covers(px, (196, 96, 604, 144));
        // The same image downscaled to a 1920 px edge keeps the same place.
        let px = aftersight_scrub::RegionRedactor::pixel_rect(&region, 1920, 1200).expect("px");
        covers(px, (129, 62, 404, 98));
    }

    #[test]
    fn offset_second_monitor_and_window_capture_subtract_the_origin() {
        // A second display to the left of and above the main one.
        let left = rect(-1920.0, -300.0, 1920.0, 1080.0);
        let region = paint(place_rect(rect(-1820.0, -200.0, 192.0, 108.0), Some(left)));
        let px = aftersight_scrub::RegionRedactor::pixel_rect(&region, 1920, 1080).expect("px");
        covers(px, (96, 96, 296, 212));
        // A window capture: the image shows only the window's rectangle.
        let window = rect(500.0, 400.0, 800.0, 600.0);
        let region = paint(place_rect(rect(540.0, 430.0, 80.0, 30.0), Some(window)));
        assert!((region.x - 0.05).abs() < 1e-6 && (region.y - 0.05).abs() < 1e-6);
        // A node on the main display is not on the left display's image.
        assert_eq!(place_rect(rect(10.0, 10.0, 50.0, 10.0), Some(left)), Placement::Offscreen);
        // No known geometry or a degenerate frame: nothing can be placed.
        assert_eq!(place_rect(rect(10.0, 10.0, 50.0, 10.0), None), Placement::Missing);
        assert_eq!(place_rect(rect(10.0, 10.0, 0.0, 10.0), Some(left)), Placement::Missing);
        assert_eq!(place_rect(rect(f64::NAN, 10.0, 5.0, 10.0), Some(left)), Placement::Missing);
    }

    fn units_for(nodes: &[&str], placements: &[Placement]) -> (String, Vec<Unit>) {
        let owned: Vec<String> = nodes.iter().map(|&n| n.to_owned()).collect();
        let (text, ranges) = join_with_ranges(&owned);
        let units = ranges
            .into_iter()
            .zip(placements)
            .map(|(range, placement)| Unit { range, placement: *placement })
            .collect();
        (text, units)
    }

    fn boxed(x: f32) -> Placement {
        Placement::Paint(NormalizedBox { x, y: 0.1, width: 0.2, height: 0.05 })
    }

    #[test]
    fn a_hit_paints_its_box_and_stores_scrubbed_text_only() {
        let line = format!("stripe key {KEY}");
        let (text, units) =
            units_for(&["Invoices", &line, "Total 12"], &[boxed(0.1), boxed(0.3), boxed(0.5)]);
        let scrubbed = scrub(&text, ScrubLevel::Standard);
        assert_ne!(scrubbed.spans.len(), 0);
        let redaction = plan(&text, &units, &scrubbed, true);
        assert!(!redaction.unmapped);
        assert_eq!(redaction.regions.len(), 1);
        assert!((redaction.regions[0].x - 0.3).abs() < 1e-6);
        assert_eq!(redaction.boxes.len(), 3);
        let hit = redaction.boxes.iter().find(|row| row.redacted).expect("redacted row");
        assert!(hit.text.contains("[REDACTED:"), "{}", hit.text);
        for row in &redaction.boxes {
            assert!(!row.text.contains(KEY), "a stored box holds the secret");
        }
        assert_eq!(
            hit_nodes(&["Invoices".into(), line, "Total 12".into()], ScrubLevel::Standard),
            [1]
        );
    }

    #[test]
    fn a_hit_without_a_box_drops_the_image() {
        let line = format!("key {KEY}");
        let (text, units) = units_for(&["Invoices", &line], &[boxed(0.1), Placement::Missing]);
        let scrubbed = scrub(&text, ScrubLevel::Standard);
        let redaction = plan(&text, &units, &scrubbed, true);
        assert!(redaction.unmapped);
        assert!(redaction.regions.is_empty(), "nothing is painted on a dropped image");
        // A clean unit without a box is fine.
        let (text, units) = units_for(&["Invoices", "Total"], &[boxed(0.1), Placement::Missing]);
        let redaction = plan(&text, &units, &scrub(&text, ScrubLevel::Standard), true);
        assert!(!redaction.unmapped);
    }

    #[test]
    fn a_secret_split_across_units_paints_both_and_leaks_neither_half() {
        let (text, units) =
            units_for(&["left sk_live_4eC3", "9HqLyjWD right"], &[boxed(0.1), boxed(0.4)]);
        let start = text.find("sk_live").expect("start");
        let end = text.find(" right").expect("end");
        let spans = vec![Span { start, end, label: Label::ApiKey }];
        let scrubbed = Scrubbed {
            text: replace_spans(&text, &spans),
            spans,
            counts: std::collections::BTreeMap::from([(Label::ApiKey, 1)]),
        };
        let redaction = plan(&text, &units, &scrubbed, true);
        assert!(!redaction.unmapped);
        assert_eq!(redaction.regions.len(), 2);
        assert_eq!(redaction.boxes[0].text, "left [REDACTED:APIKEY]");
        assert_eq!(redaction.boxes[1].text, "[REDACTED:APIKEY] right");
    }

    #[test]
    fn a_second_pass_redaction_without_a_span_drops_the_image_and_the_boxes() {
        let (text, units) = units_for(&["a b"], &[boxed(0.1)]);
        let spans = vec![Span { start: 0, end: 1, label: Label::ApiKey }];
        let scrubbed = Scrubbed {
            text: "[REDACTED:APIKEY] [REDACTED:EMAIL]".to_owned(),
            spans,
            counts: std::collections::BTreeMap::new(),
        };
        let redaction = plan(&text, &units, &scrubbed, true);
        assert!(redaction.unmapped && redaction.boxes.is_empty() && redaction.regions.is_empty());
    }

    #[test]
    fn the_box_cap_keeps_every_redacted_row_in_reading_order() {
        let row = |redacted: bool, text: &str| super::OcrBoxWrite {
            x: 0.0,
            y: 0.0,
            w: 0.1,
            h: 0.1,
            text: text.to_owned(),
            redacted,
        };
        let mut boxes: Vec<_> = (0..super::MAX_STORED_BOXES).map(|_| row(false, "c")).collect();
        boxes.push(row(true, "r"));
        super::cap_boxes(&mut boxes);
        assert_eq!(boxes.len(), super::MAX_STORED_BOXES);
        assert_eq!(boxes.last().map(|row| row.redacted), Some(true));
        assert_eq!(boxes.iter().filter(|row| row.redacted).count(), 1);
    }

    fn block(text: &str, x: f32) -> crate::TextBlock {
        crate::TextBlock { text: text.to_owned(), x, y: 0.25, width: 0.25, height: 0.25 }
    }

    #[test]
    fn a_stored_image_is_kept_painted_or_dropped() {
        use super::{redact_stored_image, StoredImage};
        let rgba = || vec![200_u8; 16 * 8 * 4];
        let clean = [block("Invoices", 0.0)];
        let keep = redact_stored_image(&rgba(), 16, 8, &clean, ScrubLevel::Standard, 0, 80);
        assert!(matches!(keep, Ok(StoredImage::Keep { ref boxes }) if boxes.len() == 1));
        let hit = [block("Invoices", 0.0), block(KEY, 0.5)];
        let replaced = redact_stored_image(&rgba(), 16, 8, &hit, ScrubLevel::Standard, 1, 80);
        let Ok(StoredImage::Replace { jpeg, boxes }) = replaced else {
            panic!("a placed hit replaces the image");
        };
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));
        assert!(boxes[1].redacted && !boxes[1].text.contains(KEY));
        // The row says two spans were scrubbed (say, one in the title), OCR
        // places one: the image is dropped.
        let short = redact_stored_image(&rgba(), 16, 8, &hit, ScrubLevel::Standard, 2, 80);
        assert!(matches!(short, Ok(StoredImage::Drop { .. })));
        // A hit without a box is dropped.
        let unboxed = [crate::TextBlock::new(KEY)];
        let dropped = redact_stored_image(&rgba(), 16, 8, &unboxed, ScrubLevel::Standard, 0, 80);
        assert!(matches!(dropped, Ok(StoredImage::Drop { .. })));
    }

    #[test]
    fn an_offscreen_hit_needs_no_paint() {
        let line = format!("key {KEY}");
        let (text, units) = units_for(&["Invoices", &line], &[boxed(0.1), Placement::Offscreen]);
        let redaction = plan(&text, &units, &scrub(&text, ScrubLevel::Standard), false);
        assert!(!redaction.unmapped);
        assert!(redaction.regions.is_empty() && redaction.boxes.is_empty());
    }
}
