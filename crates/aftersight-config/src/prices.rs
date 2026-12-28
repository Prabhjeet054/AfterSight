//! The cloud price table (ADR 0047): token prices per provider and model, for
//! the monthly budget estimate.
//!
//! The bundled table (`data/prices.toml`) lists prices checked against each
//! provider's own pricing page (P2-13, reviewed per release). The user may add a
//! `prices.toml` to the config directory; its entries replace the bundled
//! ones for the same provider and model. A request whose provider and model
//! have no price gets no estimate, and the budget check refuses it.
//!
//! The estimate is an upper-leaning guess: one token per three bytes of
//! input, plus the request's output limit at the output price, rounded up.
//!
//! Cloud speech-to-text (ADR 0049) is priced per minute of audio sent
//! (`[[stt_price]]`), rounded up to the next micro-dollar.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

/// The bundled table.
pub const BUNDLED_PRICES: &str = include_str!("../data/prices.toml");
/// The user's table, in the config directory.
pub const PRICES_FILE: &str = "prices.toml";
/// Largest table read.
pub const MAX_PRICES_BYTES: u64 = 64 * 1024;
/// Highest price accepted, dollars per million tokens.
pub const MAX_USD_PER_MTOK: f64 = 10_000.0;

/// One provider and model's prices.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    /// `cloud_providers.kind`, such as `anthropic`.
    pub provider: String,
    /// The provider's model id.
    pub model: String,
    /// Dollars per million input tokens.
    pub input_usd_per_mtok: f64,
    /// Dollars per million output tokens.
    pub output_usd_per_mtok: f64,
}

/// One speech-to-text provider and model's price.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SttPrice {
    /// `cloud_providers.kind`, such as `stt_deepgram`.
    pub provider: String,
    /// The provider's model id.
    pub model: String,
    /// Dollars per minute of audio.
    pub usd_per_minute: f64,
}

/// Highest speech-to-text price accepted, dollars per minute.
pub const MAX_USD_PER_MINUTE: f64 = 100.0;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema_version: u32,
    #[serde(default)]
    price: Vec<Price>,
    #[serde(default)]
    stt_price: Vec<SttPrice>,
}

/// Why a table was not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PriceError {
    /// Not TOML in the expected shape, or an unknown schema version.
    Invalid,
    /// A price is negative, not finite or above [`MAX_USD_PER_MTOK`].
    OutOfRange,
    /// Larger than [`MAX_PRICES_BYTES`].
    TooLarge,
    /// The file could not be read.
    Io,
}

impl PriceError {
    /// Stable code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Invalid => "AS-CONFIG-072",
            Self::OutOfRange => "AS-CONFIG-073",
            Self::TooLarge => "AS-CONFIG-074",
            Self::Io => "AS-CONFIG-075",
        }
    }
}

/// Prices by provider and model.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PriceTable {
    prices: BTreeMap<(String, String), Price>,
    stt: BTreeMap<(String, String), SttPrice>,
}

fn parse(text: &str) -> Result<File, PriceError> {
    let file: File = toml::from_str(text).map_err(|_| PriceError::Invalid)?;
    if file.schema_version != 1 {
        return Err(PriceError::Invalid);
    }
    let in_range = |usd: f64| usd.is_finite() && (0.0..=MAX_USD_PER_MTOK).contains(&usd);
    if file.price.iter().any(|price| {
        !in_range(price.input_usd_per_mtok)
            || !in_range(price.output_usd_per_mtok)
            || price.provider.trim().is_empty()
            || price.model.trim().is_empty()
    }) {
        return Err(PriceError::OutOfRange);
    }
    if file.stt_price.iter().any(|price| {
        !(price.usd_per_minute.is_finite()
            && (0.0..=MAX_USD_PER_MINUTE).contains(&price.usd_per_minute))
            || price.provider.trim().is_empty()
            || price.model.trim().is_empty()
    }) {
        return Err(PriceError::OutOfRange);
    }
    Ok(file)
}

impl PriceTable {
    /// The bundled table.
    ///
    /// # Panics
    ///
    /// Never: the bundled file is checked by a test.
    #[must_use]
    pub fn bundled() -> Self {
        let mut table = Self::default();
        if let Ok(file) = parse(BUNDLED_PRICES) {
            table.merge(file);
        }
        table
    }

    /// The bundled table with the user's `prices.toml` from `config_dir`
    /// over it. A missing file is not an error.
    ///
    /// # Errors
    ///
    /// [`PriceError`] when the user's file is unreadable, too large or
    /// invalid. The caller keeps the bundled table.
    pub fn load(config_dir: &Path) -> Result<Self, PriceError> {
        let mut table = Self::bundled();
        let path = config_dir.join(PRICES_FILE);
        match std::fs::metadata(&path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(table),
            Err(_) => return Err(PriceError::Io),
            Ok(meta) if meta.len() > MAX_PRICES_BYTES => return Err(PriceError::TooLarge),
            Ok(_) => {}
        }
        let text = std::fs::read_to_string(&path).map_err(|_| PriceError::Io)?;
        table.merge(parse(&text)?);
        Ok(table)
    }

    /// From TOML text, without the bundled table.
    ///
    /// # Errors
    ///
    /// [`PriceError::Invalid`] or [`PriceError::OutOfRange`].
    pub fn from_toml(text: &str) -> Result<Self, PriceError> {
        let mut table = Self::default();
        table.merge(parse(text)?);
        Ok(table)
    }

    fn merge(&mut self, file: File) {
        for price in file.price {
            self.prices.insert((price.provider.clone(), price.model.clone()), price);
        }
        for price in file.stt_price {
            self.stt.insert((price.provider.clone(), price.model.clone()), price);
        }
    }

    /// The speech-to-text price for a provider and model.
    #[must_use]
    pub fn stt_price(&self, provider: &str, model: &str) -> Option<&SttPrice> {
        self.stt.get(&(provider.to_owned(), model.to_owned()))
    }

    /// Estimated cost in micro-dollars of `audio_ms` of audio. `None` when
    /// the price is unknown.
    #[must_use]
    pub fn estimate_stt_micro_usd(
        &self,
        provider: &str,
        model: &str,
        audio_ms: u64,
    ) -> Option<u64> {
        let price = self.stt_price(provider, model)?;
        // Dollars per minute times minutes, in micro-dollars.
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let micro = (audio_ms as f64 / 60_000.0 * price.usd_per_minute * 1_000_000.0).ceil();
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let micro = if micro >= u64::MAX as f64 { u64::MAX } else { micro as u64 };
        Some(micro)
    }

    /// The price for a provider and model.
    #[must_use]
    pub fn price(&self, provider: &str, model: &str) -> Option<&Price> {
        self.prices.get(&(provider.to_owned(), model.to_owned()))
    }

    /// Number of prices.
    #[must_use]
    pub fn len(&self) -> usize {
        self.prices.len()
    }

    /// True when no price is listed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.prices.is_empty()
    }

    /// Estimated cost in micro-dollars of sending `input_bytes` and receiving
    /// at most `max_output_tokens`. `None` when the price is unknown.
    #[must_use]
    pub fn estimate_micro_usd(
        &self,
        provider: &str,
        model: &str,
        input_bytes: u64,
        max_output_tokens: u64,
    ) -> Option<u64> {
        let price = self.price(provider, model)?;
        let input_tokens = input_bytes.div_ceil(3);
        // Dollars per million tokens times tokens is micro-dollars.
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let micro = (input_tokens as f64)
            .mul_add(price.input_usd_per_mtok, max_output_tokens as f64 * price.output_usd_per_mtok)
            .ceil();
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let micro = if micro >= u64::MAX as f64 { u64::MAX } else { micro as u64 };
        Some(micro)
    }
}

#[cfg(test)]
mod tests {
    use super::{PriceError, PriceTable, PRICES_FILE};

    #[test]
    fn the_bundled_table_parses_and_prices_only_what_was_verified() {
        let table = PriceTable::bundled();
        assert_eq!(table.len(), 22);
        // claude-sonnet-5-6: $2 in, $10 out per million tokens.
        assert_eq!(
            table.estimate_micro_usd("anthropic", "claude-sonnet-5-6", 3000, 100),
            Some(3000)
        );
        assert_eq!(table.estimate_micro_usd("anthropic", "unknown-model", 1000, 100), None);
        assert_eq!(table.estimate_micro_usd("openai_compat", "anything", 1000, 100), None);
    }

    #[test]
    fn estimates_round_up_and_unknown_prices_give_none() {
        let table = PriceTable::from_toml(
            "schema_version = 1\n[[price]]\nprovider = \"p\"\nmodel = \"m\"\ninput_usd_per_mtok = 3.0\noutput_usd_per_mtok = 15.0\n",
        )
        .expect("table");
        // 3000 bytes = 1000 tokens * $3/Mtok = 3000 micro; 100 out * $15 = 1500.
        assert_eq!(table.estimate_micro_usd("p", "m", 3000, 100), Some(4500));
        assert_eq!(table.estimate_micro_usd("p", "m", 1, 0), Some(3));
        assert_eq!(table.estimate_micro_usd("p", "other", 1, 0), None);
    }

    #[test]
    fn speech_to_text_is_priced_per_minute() {
        let table = PriceTable::bundled();
        // gpt-transcribe: $0.0045 a minute; nova-3: $0.0052 (multilingual).
        assert_eq!(
            table.estimate_stt_micro_usd("stt_openai", "gpt-transcribe", 60_000),
            Some(4_500)
        );
        assert_eq!(table.estimate_stt_micro_usd("stt_deepgram", "nova-3", 30_000), Some(2_600));
        assert_eq!(table.estimate_stt_micro_usd("stt_deepgram", "nova-3", 1), Some(1));
        assert_eq!(table.estimate_stt_micro_usd("stt_openai", "whisper-1", 60_000), None);
        let bad = "schema_version = 1\n[[stt_price]]\nprovider = \"p\"\nmodel = \"m\"\nusd_per_minute = -1.0\n";
        assert_eq!(PriceTable::from_toml(bad), Err(PriceError::OutOfRange));
    }

    #[test]
    fn bad_tables_are_refused() {
        let price = |usd: &str| {
            format!("schema_version = 1\n[[price]]\nprovider = \"p\"\nmodel = \"m\"\ninput_usd_per_mtok = {usd}\noutput_usd_per_mtok = 1.0\n")
        };
        assert_eq!(PriceTable::from_toml(&price("-1.0")), Err(PriceError::OutOfRange));
        assert_eq!(PriceTable::from_toml(&price("nan")), Err(PriceError::OutOfRange));
        assert_eq!(PriceTable::from_toml(&price("20000.0")), Err(PriceError::OutOfRange));
        assert_eq!(PriceTable::from_toml("schema_version = 2\n"), Err(PriceError::Invalid));
        assert_eq!(
            PriceTable::from_toml("schema_version = 1\nextra = 1\n"),
            Err(PriceError::Invalid)
        );
    }

    #[test]
    fn the_users_file_overrides_the_bundled_table() {
        let dir = tempfile::tempdir().expect("dir");
        let bundled = PriceTable::bundled().len();
        assert_eq!(PriceTable::load(dir.path()).expect("no file").len(), bundled);
        std::fs::write(
            dir.path().join(PRICES_FILE),
            "schema_version = 1\n[[price]]\nprovider = \"p\"\nmodel = \"m\"\ninput_usd_per_mtok = 1.0\noutput_usd_per_mtok = 2.0\n\
             [[price]]\nprovider = \"anthropic\"\nmodel = \"claude-sonnet-5-6\"\ninput_usd_per_mtok = 9.0\noutput_usd_per_mtok = 9.0\n",
        )
        .expect("write");
        let table = PriceTable::load(dir.path()).expect("table");
        assert_eq!(table.len(), bundled + 1);
        assert!(
            (table.price("anthropic", "claude-sonnet-5-6").expect("p").input_usd_per_mtok - 9.0)
                .abs()
                < f64::EPSILON
        );
        std::fs::write(dir.path().join(PRICES_FILE), "not toml [").expect("write");
        assert_eq!(PriceTable::load(dir.path()), Err(PriceError::Invalid));
    }
}
