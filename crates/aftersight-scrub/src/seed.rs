//! BIP-39 English mnemonics. A run of exactly 12 or 24 list words is kept only
//! when the checksum matches, so ordinary prose does not become a seed phrase.

use std::sync::LazyLock;

use sha2::{Digest, Sha256};

use crate::detect::Detector;
use crate::label::{Label, Span};

/// Matches 12- and 24-word BIP-39 phrases.
pub struct SeedDetector;

impl Detector for SeedDetector {
    fn detect(&self, text: &str) -> Vec<Span> {
        seed_spans(text)
    }
}

struct Word<'a> {
    text: &'a str,
    start: usize,
    end: usize,
}

pub(crate) fn seed_spans(text: &str) -> Vec<Span> {
    let words = words(text);
    let mut spans = Vec::new();
    let mut index = 0;
    while index < words.len() {
        if word_index(words[index].text).is_none() {
            index += 1;
            continue;
        }
        let mut end = index;
        while end < words.len() && word_index(words[end].text).is_some() {
            end += 1;
        }
        let length = end - index;
        if length == 12 || length == 24 {
            let indices: Vec<u16> =
                words[index..end].iter().filter_map(|word| word_index(word.text)).collect();
            if indices.len() == length && checksum_ok(&indices) {
                spans.push(Span {
                    start: words[index].start,
                    end: words[end - 1].end,
                    label: Label::SeedPhrase,
                });
            }
        }
        index = end;
    }
    spans
}

fn words(text: &str) -> Vec<Word<'_>> {
    let mut found = Vec::new();
    let mut start = None;
    for (index, character) in text.char_indices() {
        if character.is_whitespace() {
            if let Some(word_start) = start.take() {
                found.push(Word { text: &text[word_start..index], start: word_start, end: index });
            }
        } else if start.is_none() {
            start = Some(index);
        }
    }
    if let Some(word_start) = start {
        found.push(Word { text: &text[word_start..], start: word_start, end: text.len() });
    }
    found
}

fn word_index(word: &str) -> Option<u16> {
    if !word.bytes().all(|byte| byte.is_ascii_lowercase()) {
        return None;
    }
    let position = wordlist().binary_search(&word).ok()?;
    u16::try_from(position).ok()
}

pub(crate) fn warm_up() {
    let _ = wordlist();
}

fn wordlist() -> &'static [&'static str] {
    static WORDS: LazyLock<Vec<&str>> = LazyLock::new(|| {
        include_str!("../data/bip39-english.txt").lines().filter(|line| !line.is_empty()).collect()
    });
    WORDS.as_slice()
}

fn checksum_ok(indices: &[u16]) -> bool {
    let total_bits = indices.len() * 11;
    let checksum_bits = total_bits / 33;
    let entropy_bytes = (total_bits - checksum_bits) / 8;
    let mut packed = vec![0u8; entropy_bytes + 1];
    let mut bit_index = 0;
    for index in indices {
        for shift in (0..11).rev() {
            let bit = (index >> shift) & 1;
            if bit == 1 {
                let byte = bit_index / 8;
                let offset = 7 - (bit_index % 8);
                packed[byte] |= 1 << offset;
            }
            bit_index += 1;
        }
    }
    let digest = Sha256::digest(&packed[..entropy_bytes]);
    let shift = 8 - checksum_bits;
    digest[0] >> shift == packed[entropy_bytes] >> shift
}
