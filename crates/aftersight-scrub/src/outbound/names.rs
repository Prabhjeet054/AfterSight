//! The local name pass for pseudonymization (ADR 0048).
//!
//! Person names come from two places:
//! - names the caller passes from the entity store (exact, case-insensitive,
//!   on word edges; each part of three or more letters becomes an alias for
//!   the full name);
//! - a local rule-based pass: a given name from `data/first-names.txt`
//!   followed by up to two capitalized words, or an honorific (`Dr.`, `Ms`,
//!   ...) followed by one to three capitalized words.
//!
//! Organizations (only with `cloud.pseudonymize_orgs`): names the caller
//! passes, and capitalized words ending in a legal form (`Inc`, `Ltd`,
//! `GmbH`, ...). A model-based NER pass can replace the rules later
//! (P2-20); the eval reports what the rules miss.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

static FIRST_NAMES: LazyLock<HashSet<String>> = LazyLock::new(|| {
    include_str!("../../data/first-names.txt")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_lowercase)
        .collect()
});

pub(crate) fn warm_up() {
    let _ = &*FIRST_NAMES;
    let _ = candidates();
}

fn candidates() -> &'static (Regex, Regex) {
    static RES: LazyLock<(Regex, Regex)> = LazyLock::new(|| {
        let word = r"\p{Lu}[\p{Ll}\p{Lu}'’\-]*\p{Ll}[\p{Ll}'’\-]*";
        let people = Regex::new(&format!(
            r"(?:\b(?:Mr|Mrs|Ms|Mx|Dr|Prof|Sir|Dame)\.?\s+)?\b{word}(?:\s+{word}){{0,2}}\b"
        ))
        .expect("static name pattern");
        let orgs = Regex::new(&format!(
            r"\b{word}(?:\s+{word}){{0,3}}\s+(?:Inc|Ltd|LLC|GmbH|Corp|Corporation|AG|SA|BV|PLC|Pty|SARL|Oy|AB)\b\.?"
        ))
        .expect("static org pattern");
        (people, orgs)
    });
    &RES
}

const HONORIFICS: &[&str] = &["Mr", "Mrs", "Ms", "Mx", "Dr", "Prof", "Sir", "Dame"];

/// A found name: byte range and the full value it stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Found {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) canonical: String,
}

/// Names the caller knows (entity store), plus their aliases.
pub(crate) struct KnownNames {
    regex: Option<Regex>,
    canonical: Vec<(String, String)>,
}

impl KnownNames {
    pub(crate) fn new(names: &[String]) -> Self {
        let mut canonical: Vec<(String, String)> = Vec::new();
        for name in names.iter().map(|name| name.trim()).filter(|name| name.chars().count() >= 2) {
            canonical.push((name.to_lowercase(), name.to_owned()));
            let parts: Vec<&str> = name.split_whitespace().collect();
            if parts.len() > 1 {
                for part in parts {
                    let part = part.trim_matches(|c: char| !c.is_alphanumeric());
                    if part.chars().count() >= 3 && !HONORIFICS.contains(&part) {
                        canonical.push((part.to_lowercase(), name.to_owned()));
                    }
                }
            }
        }
        canonical.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(a.0.cmp(&b.0)));
        canonical.dedup_by(|a, b| a.0 == b.0);
        let regex = if canonical.is_empty() {
            None
        } else {
            let alternatives: Vec<String> =
                canonical.iter().map(|(lower, _)| regex::escape(lower)).collect();
            Regex::new(&format!(r"(?i)\b(?:{})\b", alternatives.join("|"))).ok()
        };
        Self { regex, canonical }
    }

    pub(crate) fn find(&self, text: &str) -> Vec<Found> {
        let Some(regex) = &self.regex else { return Vec::new() };
        regex
            .find_iter(text)
            .filter_map(|found| {
                let lower = found.as_str().to_lowercase();
                self.canonical.iter().find(|(known, _)| *known == lower).map(|(_, canonical)| {
                    Found { start: found.start(), end: found.end(), canonical: canonical.clone() }
                })
            })
            .collect()
    }
}

/// People found by the local rules.
pub(crate) fn find_people(text: &str) -> Vec<Found> {
    let (people, _) = candidates();
    let mut out = Vec::new();
    for found in people.find_iter(text) {
        let words: Vec<(usize, &str)> = word_offsets(found.as_str());
        let honorific =
            words.first().is_some_and(|(_, word)| HONORIFICS.contains(&word.trim_end_matches('.')));
        let index = if honorific {
            1
        } else {
            // Start at the first given name in the run.
            match words.iter().position(|(_, word)| FIRST_NAMES.contains(&word.to_lowercase())) {
                Some(position) => position,
                None => continue,
            }
        };
        let Some((offset, _)) = words.get(index) else { continue };
        let start = found.start() + offset;
        let end = found.end();
        if start >= end {
            continue;
        }
        out.push(Found { start, end, canonical: text[start..end].to_owned() });
    }
    out
}

/// Organizations with a legal-form suffix.
pub(crate) fn find_orgs(text: &str) -> Vec<Found> {
    let (_, orgs) = candidates();
    orgs.find_iter(text)
        .map(|found| Found {
            start: found.start(),
            end: found.end(),
            canonical: found.as_str().trim_end_matches('.').to_owned(),
        })
        .collect()
}

fn word_offsets(run: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut start = None;
    for (index, ch) in run.char_indices() {
        if ch.is_whitespace() {
            if let Some(begin) = start.take() {
                out.push((begin, &run[begin..index]));
            }
        } else if start.is_none() {
            start = Some(index);
        }
    }
    if let Some(begin) = start {
        out.push((begin, &run[begin..]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{find_orgs, find_people, KnownNames};

    fn values(found: &[super::Found], text: &str) -> Vec<String> {
        found.iter().map(|f| text[f.start..f.end].to_owned()).collect()
    }

    #[test]
    fn given_names_and_honorifics_start_a_name() {
        let text =
            "Lunch with Priya Raman, then Dr. Okafor and Ms Ngozi Adeyemi. The Budget Review";
        assert_eq!(values(&find_people(text), text), ["Priya Raman", "Okafor", "Ngozi Adeyemi"]);
    }

    #[test]
    fn known_names_and_their_parts_map_to_the_full_name() {
        let known = KnownNames::new(&["Dana Whitfield".to_owned(), "Xu".to_owned()]);
        let text = "dana whitfield approved; Whitfield said Dana will call. Xu agreed.";
        let found = known.find(text);
        assert_eq!(values(&found, text), ["dana whitfield", "Whitfield", "Dana", "Xu"]);
        assert!(found[..3].iter().all(|f| f.canonical == "Dana Whitfield"));
        assert_eq!(found[3].canonical, "Xu");
    }

    #[test]
    fn organizations_need_a_legal_form() {
        let text = "Contract with Northwind Traders Ltd. and Globex Corporation, not Apple pie";
        assert_eq!(
            values(&find_orgs(text), text),
            ["Northwind Traders Ltd.", "Globex Corporation"]
        );
    }
}
