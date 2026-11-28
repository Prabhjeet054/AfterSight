//! PEM private-key blocks. The span runs from the BEGIN line through the END line.

use crate::detect::Detector;
use crate::label::{Label, Span};

/// Recognizes `-----BEGIN ... PRIVATE KEY-----` blocks, including the body.
pub struct PemDetector;

impl Detector for PemDetector {
    fn detect(&self, text: &str) -> Vec<Span> {
        pem_spans(text)
    }
}

pub(crate) fn pem_spans(text: &str) -> Vec<Span> {
    const BEGIN: &str = "-----BEGIN ";
    let mut spans = Vec::new();
    let mut search = 0;
    while let Some(relative) = text[search..].find(BEGIN) {
        let start = search + relative;
        let header_end = text[start..].find('\n').map_or(text.len(), |offset| start + offset);
        let header = &text[start..header_end];
        if !header.to_ascii_uppercase().contains("PRIVATE KEY") {
            search = start + BEGIN.len();
            continue;
        }
        let end = end_of_block(text, start);
        if end > start {
            spans.push(Span { start, end, label: Label::PrivateKeyBlock });
        }
        search = end.max(start + BEGIN.len());
    }
    spans
}

/// The matching END line, or the end of the text when the footer was not captured.
fn end_of_block(text: &str, start: usize) -> usize {
    let mut search = start + "-----BEGIN ".len();
    while let Some(relative) = text[search..].find("-----END ") {
        let end_start = search + relative;
        let line_end = text[end_start..].find('\n').map_or(text.len(), |offset| end_start + offset);
        let line = &text[end_start..line_end];
        if line.to_ascii_uppercase().contains("PRIVATE KEY") {
            return line_end;
        }
        search = end_start + "-----END ".len();
    }
    text.len()
}
