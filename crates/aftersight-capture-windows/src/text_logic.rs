//! OCR line boxes and trigger classification, independent of Windows.

use crate::model::{HookEvent, OcrLine};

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

/// Lines with boxes: each line's box is the union of its word boxes
/// (`OcrLine` has none of its own), normalized to `width` by `height`.
/// Empty lines are dropped; a line without words gets an empty box.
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

/// What a hook event means for the trigger engine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    /// Another process came to the front: an app switch, immediately.
    AppSwitch,
    /// The same app's window or title changed, or a window was restored:
    /// debounced 500 ms into one window-focus trigger.
    FocusOrTitle,
}

/// Tracks the foreground process to tell an app switch from a window switch.
#[derive(Debug, Default)]
pub struct Classifier {
    last_pid: Option<u32>,
}

impl Classifier {
    /// Classifies one event.
    pub fn classify(&mut self, event: HookEvent) -> Kind {
        match event {
            HookEvent::Foreground { pid } => {
                let switched = self.last_pid != Some(pid);
                self.last_pid = Some(pid);
                if switched {
                    Kind::AppSwitch
                } else {
                    Kind::FocusOrTitle
                }
            }
            HookEvent::ForegroundTitle | HookEvent::Restored => Kind::FocusOrTitle,
        }
    }
}

/// Milliseconds since the last input, from two `GetTickCount` readings.
/// Both are 32-bit and wrap after 49.7 days; the wrapping difference stays
/// right across one wrap.
#[must_use]
pub fn input_age_ms(now_tick: u32, last_input_tick: u32) -> i64 {
    i64::from(now_tick.wrapping_sub(last_input_tick))
}

#[cfg(test)]
mod tests {
    use super::{input_age_ms, normalize_lines, Classifier, Kind};
    use crate::model::{HookEvent, OcrLine};

    #[test]
    fn line_boxes_are_word_unions_normalized_to_the_image() {
        let lines = vec![
            OcrLine {
                text: "Hello world".to_owned(),
                words: vec![(10.0, 20.0, 30.0, 10.0), (50.0, 18.0, 40.0, 14.0)],
            },
            OcrLine { text: "  ".to_owned(), words: vec![] },
            OcrLine { text: "no words".to_owned(), words: vec![] },
        ];
        let out = normalize_lines(lines, 100, 100);
        assert_eq!(out.len(), 2);
        let first = &out[0];
        assert!((first.x - 0.10).abs() < 1e-6 && (first.y - 0.18).abs() < 1e-6);
        assert!((first.width - 0.80).abs() < 1e-6 && (first.height - 0.14).abs() < 1e-6);
        assert_eq!((out[1].width, out[1].height), (0.0, 0.0));
    }

    #[test]
    fn a_new_process_is_an_app_switch_and_the_rest_debounce() {
        let mut classifier = Classifier::default();
        assert_eq!(classifier.classify(HookEvent::Foreground { pid: 7 }), Kind::AppSwitch);
        assert_eq!(classifier.classify(HookEvent::Foreground { pid: 7 }), Kind::FocusOrTitle);
        assert_eq!(classifier.classify(HookEvent::ForegroundTitle), Kind::FocusOrTitle);
        assert_eq!(classifier.classify(HookEvent::Restored), Kind::FocusOrTitle);
        assert_eq!(classifier.classify(HookEvent::Foreground { pid: 9 }), Kind::AppSwitch);
    }

    #[test]
    fn input_age_survives_the_tick_count_wrap() {
        assert_eq!(input_age_ms(5_000, 1_000), 4_000);
        assert_eq!(input_age_ms(100, u32::MAX - 99), 200);
        assert_eq!(input_age_ms(7, 7), 0);
    }
}
