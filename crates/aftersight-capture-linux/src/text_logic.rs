//! OCR output parsing and line boxes, trigger classification and the
//! accessibility guidance, independent of Linux.

use crate::model::{OcrLine, OsEvent};

/// Tesseract's TSV output (`TessBaseAPIGetTsvText`) as lines with word
/// boxes. Columns: level, page, block, paragraph, line, word, left, top,
/// width, height, confidence, text. Words (level 5) with a confidence of
/// at least 0 and non-blank text are grouped by (page, block, paragraph,
/// line). Malformed rows are skipped.
#[must_use]
pub fn parse_tsv(tsv: &str) -> Vec<OcrLine> {
    let mut lines: Vec<((u32, u32, u32, u32), OcrLine)> = Vec::new();
    for row in tsv.lines() {
        let cols: Vec<&str> = row.splitn(12, '\t').collect();
        if cols.len() < 12 || cols[0] != "5" {
            continue;
        }
        let num = |i: usize| cols[i].trim().parse::<u32>().ok();
        let float = |i: usize| cols[i].trim().parse::<f32>().ok();
        let (Some(page), Some(block), Some(par), Some(line)) = (num(1), num(2), num(3), num(4))
        else {
            continue;
        };
        let (Some(left), Some(top), Some(width), Some(height), Some(conf)) =
            (float(6), float(7), float(8), float(9), float(10))
        else {
            continue;
        };
        let text = cols[11].trim();
        if conf < 0.0 || text.is_empty() {
            continue;
        }
        let key = (page, block, par, line);
        let word = (left, top, width, height);
        match lines.last_mut() {
            Some((last, current)) if *last == key => {
                current.text.push(' ');
                current.text.push_str(text);
                current.words.push(word);
            }
            _ => lines.push((key, OcrLine { text: text.to_owned(), words: vec![word] })),
        }
    }
    lines.into_iter().map(|(_, line)| line).collect()
}

/// One OCR line with its box normalized to the image (0 through 1, origin
/// top left), as `aftersight_capture::TextBlock` stores it.
#[derive(Clone, Debug, PartialEq)]
pub struct NormalizedLine {
    /// The text.
    pub text: String,
    /// Left.
    pub x: f32,
    /// Top.
    pub y: f32,
    /// Width.
    pub width: f32,
    /// Height.
    pub height: f32,
}

/// Each line's box is the union of its word boxes, normalized to `width`
/// by `height`. Blank lines are dropped; a line without words gets an
/// empty box.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn normalize_lines(lines: Vec<OcrLine>, width: u32, height: u32) -> Vec<NormalizedLine> {
    let (w, h) = (width.max(1) as f32, height.max(1) as f32);
    lines
        .into_iter()
        .filter(|line| !line.text.trim().is_empty())
        .map(|line| {
            let bounds = line.words.iter().fold(None, |acc: Option<(f32, f32, f32, f32)>, word| {
                let (x0, y0, x1, y1) = (word.0, word.1, word.0 + word.2, word.1 + word.3);
                Some(acc.map_or((x0, y0, x1, y1), |(a, b, c, d)| {
                    (a.min(x0), b.min(y0), c.max(x1), d.max(y1))
                }))
            });
            let clamp = |v: f32| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
            let (x, y, right, bottom) = bounds.map_or((0.0, 0.0, 0.0, 0.0), |(x0, y0, x1, y1)| {
                (clamp(x0 / w), clamp(y0 / h), clamp(x1 / w), clamp(y1 / h))
            });
            NormalizedLine { text: line.text, x, y, width: right - x, height: bottom - y }
        })
        .collect()
}

/// What an OS event means for the trigger engine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    /// Another app came to the front: an app switch, immediately.
    AppSwitch,
    /// The same app's window, focus or title changed: debounced.
    FocusOrTitle,
    /// Part of an app switch just reported (focus landing in the new window,
    /// its title, the same switch from a second source): no trigger of its
    /// own, the switch's capture already sees it.
    PartOfSwitch,
}

/// How long after an app switch its own focus and title events arrive.
pub const SWITCH_SETTLE_MS: i64 = 400;

/// Tracks the active app to tell an app switch from a window switch.
#[derive(Debug, Default)]
pub struct Classifier {
    last_app: Option<String>,
    switched_ms: Option<i64>,
}

impl Classifier {
    /// Classifies one event that arrived at `now_ms`.
    pub fn classify(&mut self, event: &OsEvent, now_ms: i64) -> Kind {
        let settling =
            self.switched_ms.is_some_and(|at| now_ms.saturating_sub(at) < SWITCH_SETTLE_MS);
        match event {
            OsEvent::Activated { app } => {
                let switched = self.last_app.as_deref() != Some(app.as_str());
                self.last_app = Some(app.clone());
                if switched {
                    self.switched_ms = Some(now_ms);
                    Kind::AppSwitch
                } else if settling {
                    Kind::PartOfSwitch
                } else {
                    Kind::FocusOrTitle
                }
            }
            OsEvent::Focus | OsEvent::Title if settling => Kind::PartOfSwitch,
            OsEvent::Focus | OsEvent::Title => Kind::FocusOrTitle,
        }
    }
}

/// How to turn accessibility on, shown with `Degraded(NoAx)`.
pub const NO_AX_GUIDANCE: &str = "Accessibility is off, so Aftersight reads text with OCR only and cannot recognize password fields. Turn it on with: gsettings set org.gnome.desktop.interface toolkit-accessibility true (GNOME), or System Settings > Accessibility on KDE; then restart your apps.";

#[cfg(test)]
mod tests {
    use super::{normalize_lines, parse_tsv, Classifier, Kind};
    use crate::model::{OcrLine, OsEvent};

    #[test]
    fn tsv_words_group_into_lines_and_noise_is_dropped() {
        let tsv = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n\
1\t1\t0\t0\t0\t0\t0\t0\t100\t100\t-1\t\n\
4\t1\t1\t1\t1\t0\t10\t20\t80\t14\t-1\t\n\
5\t1\t1\t1\t1\t1\t10\t20\t30\t10\t96.5\tHello\n\
5\t1\t1\t1\t1\t2\t50\t18\t40\t14\t91\tworld\n\
5\t1\t1\t1\t2\t1\t10\t40\t20\t10\t-1\tghost\n\
5\t1\t1\t1\t2\t2\t40\t40\t20\t10\t80\t \n\
5\t1\t2\t1\t1\t1\t5\t60\t30\t10\t88\tSecond\n\
5\tbad\trow\n";
        let lines = parse_tsv(tsv);
        assert_eq!(
            lines,
            vec![
                OcrLine {
                    text: "Hello world".into(),
                    words: vec![(10.0, 20.0, 30.0, 10.0), (50.0, 18.0, 40.0, 14.0)]
                },
                OcrLine { text: "Second".into(), words: vec![(5.0, 60.0, 30.0, 10.0)] },
            ]
        );
        let out = normalize_lines(lines, 100, 100);
        assert!((out[0].x - 0.10).abs() < 1e-6 && (out[0].y - 0.18).abs() < 1e-6);
        assert!((out[0].width - 0.80).abs() < 1e-6 && (out[0].height - 0.14).abs() < 1e-6);
    }

    #[test]
    fn a_new_app_is_an_app_switch_and_the_rest_debounce() {
        let mut classifier = Classifier::default();
        let firefox = OsEvent::Activated { app: "4242".into() };
        assert_eq!(classifier.classify(&firefox, 0), Kind::AppSwitch);
        // The switch's own events: a second source, focus landing, the title.
        assert_eq!(classifier.classify(&firefox, 5), Kind::PartOfSwitch);
        assert_eq!(classifier.classify(&OsEvent::Focus, 120), Kind::PartOfSwitch);
        assert_eq!(classifier.classify(&OsEvent::Title, 390), Kind::PartOfSwitch);
        // Later ones are the user's: debounced focus and title changes.
        assert_eq!(classifier.classify(&firefox, 1_000), Kind::FocusOrTitle);
        assert_eq!(classifier.classify(&OsEvent::Title, 1_100), Kind::FocusOrTitle);
        assert_eq!(classifier.classify(&OsEvent::Focus, 1_200), Kind::FocusOrTitle);
        assert_eq!(
            classifier.classify(&OsEvent::Activated { app: "77".into() }, 1_300),
            Kind::AppSwitch
        );
    }
}
