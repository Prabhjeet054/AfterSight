//! Pseudonyms (ADR 0048): stable tokens such as `[PERSON_48213907]` for
//! names, emails and phone numbers, and the in-memory reverse map.
//!
//! Each request has its own key: `HMAC-SHA256(pseudonym_key, label ||
//! request_nonce)`, with a fresh random nonce per request. The number is
//! `HMAC-SHA256(request_key, kind || 0 || normalized value)`, the first four
//! bytes as a big-endian integer modulo 10^8. So the same person gets the
//! same token within a request and an unrelated one in the next: a provider
//! cannot link people across requests by token. Within one request two
//! different values never share a token: a collision is resolved by hashing
//! again with a counter.
//!
//! The reverse map ([`Rehydrator`]) is never serialized, logged, cloned or
//! stored. Its values are wiped when it is dropped.

use std::collections::HashMap;
use std::fmt;
use std::sync::LazyLock;

use hmac::{Hmac, Mac};
use regex::Regex;
use sha2::Sha256;
use zeroize::{Zeroize, Zeroizing};

/// The per-install pseudonym key (`KeyClass::Pseudonym`, derived from the
/// master key by the daemon). Wiped on drop; never printed.
pub struct PseudonymKey(Zeroizing<[u8; 32]>);

impl PseudonymKey {
    /// Wraps derived key bytes.
    #[must_use]
    pub fn new(bytes: [u8; 32]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// The key for one request. `nonce` must be fresh and random for every
    /// request (the caller takes it from the OS RNG).
    #[must_use]
    pub fn for_request(&self, nonce: &[u8; 16]) -> Self {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(self.0.as_ref())
            .expect("hmac takes any key length");
        mac.update(b"aftersight.pseudonym.request.v1");
        mac.update(nonce);
        let mut bytes: [u8; 32] = mac.finalize().into_bytes().into();
        let key = Self::new(bytes);
        bytes.zeroize();
        key
    }
}

impl fmt::Debug for PseudonymKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PseudonymKey([redacted])")
    }
}

/// What a token stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PseudonymKind {
    /// A person's name.
    Person,
    /// An organization's name (only with `cloud.pseudonymize_orgs`).
    Org,
    /// An email address.
    Email,
    /// A telephone number.
    Phone,
}

impl PseudonymKind {
    /// The token prefix: `PERSON`, `ORG`, `EMAIL`, `PHONE`.
    #[must_use]
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::Person => "PERSON",
            Self::Org => "ORG",
            Self::Email => "EMAIL",
            Self::Phone => "PHONE",
        }
    }
}

/// The comparison form of a value: emails lowercased; phones as digits
/// (with a leading `+`); names lowercased with runs of space and
/// punctuation collapsed.
#[must_use]
pub fn normalize(kind: PseudonymKind, value: &str) -> String {
    match kind {
        PseudonymKind::Email => value.trim().to_lowercase(),
        PseudonymKind::Phone => {
            let plus = value.trim_start().starts_with('+');
            let digits: String = value.chars().filter(char::is_ascii_digit).collect();
            if plus {
                format!("+{digits}")
            } else {
                digits
            }
        }
        PseudonymKind::Person | PseudonymKind::Org => {
            let mut out = String::with_capacity(value.len());
            for word in value
                .split(|c: char| c.is_whitespace() || matches!(c, '.' | ',' | '’' | '\''))
                .filter(|word| !word.is_empty())
            {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.extend(word.chars().flat_map(char::to_lowercase));
            }
            out
        }
    }
}

fn number(key: &PseudonymKey, kind: PseudonymKind, normalized: &str, counter: u32) -> u32 {
    let mut mac =
        <Hmac<Sha256> as Mac>::new_from_slice(key.0.as_ref()).expect("hmac takes any key length");
    mac.update(kind.prefix().as_bytes());
    mac.update(&[0]);
    mac.update(normalized.as_bytes());
    if counter > 0 {
        mac.update(&counter.to_be_bytes());
    }
    let digest = mac.finalize().into_bytes();
    u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 100_000_000
}

/// The token for `value` with no collision handling: what the first value
/// in a request with this normalized form gets.
#[must_use]
pub fn pseudonym_token(key: &PseudonymKey, kind: PseudonymKind, value: &str) -> String {
    format!("[{}_{}]", kind.prefix(), number(key, kind, &normalize(kind, value), 0))
}

/// Every token in `text`: `[PERSON_n]`, `[ORG_n]`, `[EMAIL_n]`, `[PHONE_n]`.
pub(crate) fn token_regex() -> &'static Regex {
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\[(?:PERSON|ORG|EMAIL|PHONE)_\d{1,8}\]").expect("static token pattern")
    });
    &TOKEN
}

/// Tokens assigned in one request.
pub(crate) struct Pseudonyms<'k> {
    key: &'k PseudonymKey,
    by_value: HashMap<(PseudonymKind, String), String>,
    taken: HashMap<String, (PseudonymKind, String)>,
    reverse: Vec<(String, Zeroizing<String>)>,
}

impl<'k> Pseudonyms<'k> {
    pub(crate) fn new(key: &'k PseudonymKey) -> Self {
        Self { key, by_value: HashMap::new(), taken: HashMap::new(), reverse: Vec::new() }
    }

    /// The token for `value`, assigning one the first time.
    pub(crate) fn token(&mut self, kind: PseudonymKind, value: &str) -> String {
        let normalized = normalize(kind, value);
        if let Some(token) = self.by_value.get(&(kind, normalized.clone())) {
            return token.clone();
        }
        let mut counter = 0;
        let token = loop {
            let token =
                format!("[{}_{}]", kind.prefix(), number(self.key, kind, &normalized, counter));
            if !self.taken.contains_key(&token) {
                break token;
            }
            counter += 1;
        };
        self.taken.insert(token.clone(), (kind, normalized.clone()));
        self.by_value.insert((kind, normalized), token.clone());
        self.reverse.push((token.clone(), Zeroizing::new(value.trim().to_owned())));
        token
    }

    /// Links an alias (a first name alone) to the token of the full name.
    pub(crate) fn alias(&mut self, kind: PseudonymKind, alias: &str, token: &str) {
        self.by_value.entry((kind, normalize(kind, alias))).or_insert_with(|| token.to_owned());
    }

    pub(crate) fn into_rehydrator(mut self) -> Rehydrator {
        for (_, normalized) in self.taken.values_mut() {
            normalized.zeroize();
        }
        for ((_, normalized), _) in self.by_value.drain() {
            let mut normalized = normalized;
            normalized.zeroize();
        }
        Rehydrator { map: std::mem::take(&mut self.reverse) }
    }
}

impl Drop for Pseudonyms<'_> {
    fn drop(&mut self) {
        for (_, normalized) in self.taken.values_mut() {
            normalized.zeroize();
        }
    }
}

/// The reverse map for one request: token to the real value. Lives only in
/// memory, for re-hydrating the answer locally. Not `Clone`, not
/// serializable, `Debug` shows only the count, and the values are wiped on
/// drop or [`Zeroize::zeroize`].
pub struct Rehydrator {
    map: Vec<(String, Zeroizing<String>)>,
}

impl Rehydrator {
    /// An empty map (pseudonymization off).
    #[must_use]
    pub fn empty() -> Self {
        Self { map: Vec::new() }
    }

    /// `text` with every token this request assigned replaced by its real
    /// value. Tokens it did not assign stay as they are. For local display
    /// only.
    #[must_use]
    pub fn rehydrate(&self, text: &str) -> String {
        token_regex()
            .replace_all(text, |caps: &regex::Captures<'_>| {
                let token = &caps[0];
                self.map
                    .iter()
                    .find(|(known, _)| known == token)
                    .map_or_else(|| token.to_owned(), |(_, real)| real.as_str().to_owned())
            })
            .into_owned()
    }

    /// Tokens assigned.
    #[must_use]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// True when nothing was pseudonymized.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

impl Zeroize for Rehydrator {
    fn zeroize(&mut self) {
        for (token, real) in &mut self.map {
            token.zeroize();
            real.zeroize();
        }
        self.map.clear();
    }
}

impl Drop for Rehydrator {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl fmt::Debug for Rehydrator {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Rehydrator({} tokens)", self.map.len())
    }
}

#[cfg(test)]
mod tests {
    use zeroize::Zeroize;

    use super::{normalize, pseudonym_token, PseudonymKey, PseudonymKind, Pseudonyms};

    fn key() -> PseudonymKey {
        PseudonymKey::new([7; 32])
    }

    #[test]
    fn the_same_value_gets_the_same_token_and_normalizes() {
        let key = key();
        let mut names = Pseudonyms::new(&key);
        let a = names.token(PseudonymKind::Person, "Dana Whitfield");
        let b = names.token(PseudonymKind::Person, "dana  WHITFIELD");
        let c = names.token(PseudonymKind::Email, "Dana@Example.com");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.starts_with("[PERSON_") && c.starts_with("[EMAIL_"));
        assert_eq!(normalize(PseudonymKind::Phone, "+1 (555) 010-2233"), "+15550102233");
        assert_eq!(a, pseudonym_token(&key, PseudonymKind::Person, "Dana Whitfield"));
    }

    #[test]
    fn a_collision_inside_a_request_is_resolved() {
        let key = key();
        let mut names = Pseudonyms::new(&key);
        // Another value already holds the token "B" would get, as a
        // collision would leave it.
        let natural = pseudonym_token(&key, PseudonymKind::Person, "B");
        names.taken.insert(natural.clone(), (PseudonymKind::Person, "someone else".to_owned()));
        let second = names.token(PseudonymKind::Person, "B");
        assert_ne!(second, natural);
        assert_eq!(names.token(PseudonymKind::Person, "b"), second, "and it stays stable");
    }

    #[test]
    fn the_rehydrator_restores_and_is_wiped() {
        let key = key();
        let mut names = Pseudonyms::new(&key);
        let token = names.token(PseudonymKind::Person, "Priya Raman");
        let mut back = names.into_rehydrator();
        let answer = format!("Ask {token} and [PERSON_1] about it.");
        assert_eq!(back.rehydrate(&answer), "Ask Priya Raman and [PERSON_1] about it.");
        assert_eq!(format!("{back:?}"), "Rehydrator(1 tokens)");
        back.zeroize();
        assert!(back.is_empty());
        assert_eq!(back.rehydrate(&answer), answer, "nothing to restore after the wipe");
    }

    #[test]
    fn tokens_differ_across_requests() {
        let key = key();
        let first =
            pseudonym_token(&key.for_request(&[1; 16]), PseudonymKind::Person, "Priya Raman");
        let again =
            pseudonym_token(&key.for_request(&[1; 16]), PseudonymKind::Person, "Priya Raman");
        let next =
            pseudonym_token(&key.for_request(&[2; 16]), PseudonymKind::Person, "Priya Raman");
        assert_eq!(first, again);
        assert_ne!(first, next, "a new request, a new token");
    }

    #[test]
    fn the_key_is_never_printed() {
        assert_eq!(format!("{:?}", key()), "PseudonymKey([redacted])");
    }
}
