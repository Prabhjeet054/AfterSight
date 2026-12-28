//! Labels, byte spans, and the scrub result.

use std::collections::BTreeMap;
use std::fmt;

/// Maximum characters kept in a window title after scrubbing.
pub const TITLE_MAX_CHARS: usize = 512;

/// Why a span was removed.
///
/// The stored marker is `[REDACTED:<TOKEN>]`, with the token from [`Label::token`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Label {
    /// A password or other secret introduced by a context cue.
    Password,
    /// A generic API key assignment.
    ApiKey,
    /// A JSON Web Token (`eyJ...`).
    Jwt,
    /// A PEM `BEGIN ... PRIVATE KEY` block, including every line inside it.
    PrivateKeyBlock,
    /// A payment-card number that passes Luhn, or a card-shaped number at strict.
    CreditCard,
    /// An IBAN whose mod-97 check digit matches.
    Iban,
    /// An email address.
    Email,
    /// A telephone number.
    Phone,
    /// A US Social Security number.
    Ssn,
    /// A one-time code.
    OtpCode,
    /// A long mixed-charset token whose Shannon entropy is above the level's threshold.
    HighEntropy,
    /// An AWS access key id (`AKIA` / `ASIA`).
    AwsKey,
    /// A Google API key (`AIza`).
    GcpKey,
    /// A GitHub personal or fine-grained token.
    GitHubToken,
    /// A Slack token (`xoxb`, `xoxp`, and the other `xox*` forms).
    SlackToken,
    /// A Stripe secret, restricted, or publishable key.
    StripeKey,
    /// An OpenAI-style `sk-` key.
    OpenAiKey,
    /// An Anthropic `sk-ant-` key.
    AnthropicKey,
    /// A `Bearer` authorization token.
    GenericBearer,
    /// A URL that carries userinfo (`user:password@host`).
    ConnectionString,
    /// A 12- or 24-word BIP-39 mnemonic with a valid checksum.
    SeedPhrase,
    /// A long number read out loud (6 or more digits) that is not a card,
    /// code, or phone number: an account or ID number. Speech transcripts only.
    SpokenNumber,
    /// A street address or postal code (outbound only).
    PostalAddress,
    /// A national identity number other than a US SSN (outbound only).
    NationalId,
    /// An IPv4 or IPv6 address (outbound only).
    IpAddress,
    /// A host name on a non-public suffix (`*.local`, `*.internal`, `*.corp`, ...)
    /// (outbound only).
    InternalHost,
    /// A file path that names a user's home directory (outbound only).
    UserPath,
    /// A term on the user's custom block list (outbound only).
    Blocked,
}

impl Label {
    /// Stable uppercase token used inside `[REDACTED:<TOKEN>]`.
    pub const fn token(self) -> &'static str {
        match self {
            Self::Password => "PASSWORD",
            Self::ApiKey => "APIKEY",
            Self::Jwt => "JWT",
            Self::PrivateKeyBlock => "PRIVATEKEY",
            Self::CreditCard => "CREDITCARD",
            Self::Iban => "IBAN",
            Self::Email => "EMAIL",
            Self::Phone => "PHONE",
            Self::Ssn => "SSN",
            // `OTP` before 0.2: text stored earlier keeps the old token.
            Self::OtpCode => "OTPCODE",
            Self::HighEntropy => "HIGHENTROPY",
            Self::AwsKey => "AWSKEY",
            Self::GcpKey => "GCPKEY",
            Self::GitHubToken => "GITHUBTOKEN",
            Self::SlackToken => "SLACKTOKEN",
            Self::StripeKey => "STRIPEKEY",
            Self::OpenAiKey => "OPENAIKEY",
            Self::AnthropicKey => "ANTHROPICKEY",
            Self::GenericBearer => "BEARER",
            Self::ConnectionString => "CONNECTIONSTRING",
            Self::SeedPhrase => "SEEDPHRASE",
            Self::SpokenNumber => "NUMBER",
            Self::PostalAddress => "ADDRESS",
            Self::NationalId => "NATIONALID",
            Self::IpAddress => "IP",
            Self::InternalHost => "INTERNALHOST",
            Self::UserPath => "USERPATH",
            Self::Blocked => "BLOCKED",
        }
    }

    /// Lower wins when overlapping spans are merged.
    pub(crate) const fn rank(self) -> u8 {
        match self {
            Self::OpenAiKey => 0,
            Self::AnthropicKey => 1,
            Self::AwsKey => 2,
            Self::GcpKey => 3,
            Self::GitHubToken => 4,
            Self::SlackToken => 5,
            Self::StripeKey => 6,
            Self::PrivateKeyBlock => 7,
            Self::SeedPhrase => 8,
            Self::Jwt => 9,
            Self::ConnectionString => 10,
            Self::GenericBearer => 11,
            Self::CreditCard => 12,
            Self::Iban => 13,
            Self::Ssn => 14,
            Self::OtpCode => 15,
            Self::Password => 16,
            Self::ApiKey => 17,
            Self::Email => 18,
            // An address that a phone pattern also matches is an address.
            Self::IpAddress => 19,
            Self::Phone => 20,
            Self::HighEntropy => 21,
            Self::SpokenNumber => 22,
            Self::Blocked => 23,
            Self::NationalId => 24,
            Self::PostalAddress => 25,
            Self::UserPath => 26,
            Self::InternalHost => 27,
        }
    }
}

impl fmt::Display for Label {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.token())
    }
}

/// A half-open byte range in the original text.
///
/// `start` and `end` are on char boundaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    /// First byte of the match.
    pub start: usize,
    /// Byte just past the match.
    pub end: usize,
    /// Why this range is sensitive.
    pub label: Label,
}

/// Text after replacement, the spans that were removed, and how many of each label.
///
/// `spans` refer to the input, not to [`Scrubbed::text`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scrubbed {
    /// Input with each merged span replaced by `[REDACTED:<LABEL>]`.
    pub text: String,
    /// Merged spans in the original text, ordered by start.
    pub spans: Vec<Span>,
    /// How many merged spans carried each label.
    pub counts: BTreeMap<Label, usize>,
}

impl Scrubbed {
    /// Number of replacements. This is the value stored as `redaction_count`.
    pub fn redaction_count(&self) -> usize {
        self.spans.len()
    }
}
