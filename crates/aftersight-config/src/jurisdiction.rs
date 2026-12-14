//! Recording-consent rules by jurisdiction, read from the table in
//! `docs/LEGAL_AUDIO.md` (compiled in, so the document and the product
//! cannot disagree). `mixed` and `unclear` rows count as all-party; a code
//! without a row uses its country's row, and anything else is all-party:
//! when in doubt, the stricter rule.

use std::sync::OnceLock;

use crate::phase1::{MeetingNoticeLevel, JURISDICTION_UNSET};

const LEGAL_AUDIO: &str = include_str!("../../../docs/LEGAL_AUDIO.md");

/// What the law asks before recording a conversation the user is part of.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ConsentRule {
    /// One participant (the user) may consent.
    OneParty,
    /// Everyone must consent (also mixed and unclear jurisdictions).
    AllParty,
}

/// One row of the jurisdiction table.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Jurisdiction {
    /// ISO 3166 code, such as `US-CA`.
    pub code: String,
    /// Display name.
    pub name: String,
    /// The rule Aftersight applies.
    pub rule: ConsentRule,
}

/// What a meeting start shows.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum MeetingNotice {
    /// The consent banner. Only the user's microphone is kept until they
    /// choose "Recording OK".
    Banner,
    /// A smaller reminder; recording goes ahead.
    Reminder,
}

fn parse(text: &str) -> Vec<Jurisdiction> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        // | `CODE` | Name | Summary | `class` | ... |
        if cells.len() < 6 || !cells[1].starts_with('`') {
            continue;
        }
        let code = cells[1].trim_matches('`');
        let class = cells[4].trim_matches('`');
        let rule = match class {
            "one_party" => ConsentRule::OneParty,
            "all_party" | "mixed" | "unclear" => ConsentRule::AllParty,
            _ => continue,
        };
        if crate::valid_jurisdiction(code) && code != JURISDICTION_UNSET {
            rows.push(Jurisdiction { code: code.to_owned(), name: cells[2].to_owned(), rule });
        }
    }
    rows
}

/// Every jurisdiction in `docs/LEGAL_AUDIO.md`, in table order.
#[must_use]
pub fn jurisdictions() -> &'static [Jurisdiction] {
    static TABLE: OnceLock<Vec<Jurisdiction>> = OnceLock::new();
    TABLE.get_or_init(|| parse(LEGAL_AUDIO))
}

/// The jurisdiction's row, if the table has one.
#[must_use]
pub fn jurisdiction(code: &str) -> Option<&'static Jurisdiction> {
    jurisdictions().iter().find(|row| row.code == code)
}

/// The rule for `code`: its row, else its country's row, else all-party.
#[must_use]
pub fn consent_rule(code: &str) -> ConsentRule {
    let country = code.split_once('-').map_or(code, |(country, _)| country);
    jurisdiction(code)
        .or_else(|| jurisdiction(country))
        .map_or(ConsentRule::AllParty, |row| row.rule)
}

/// What a meeting start shows for `code` at `level`. `AlwaysAsk` can only
/// make it stricter: an all-party place always gets the banner.
#[must_use]
pub fn meeting_notice(code: &str, level: MeetingNoticeLevel) -> MeetingNotice {
    match (consent_rule(code), level) {
        (ConsentRule::OneParty, MeetingNoticeLevel::ByJurisdiction) => MeetingNotice::Reminder,
        _ => MeetingNotice::Banner,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_is_read_from_legal_audio() {
        let rows = jurisdictions();
        // 68 rows: 44 one-party, 16 all-party, 5 mixed, 3 unclear.
        assert_eq!(rows.len(), 68);
        let one = rows.iter().filter(|row| row.rule == ConsentRule::OneParty).count();
        assert_eq!((one, rows.len() - one), (44, 24));
        assert_eq!(consent_rule("US-CA"), ConsentRule::AllParty);
        assert_eq!(consent_rule("US-NY"), ConsentRule::OneParty);
        assert_eq!(consent_rule("US-CT"), ConsentRule::AllParty, "mixed is all-party");
        assert_eq!(consent_rule("IN"), ConsentRule::AllParty, "unclear is all-party");
        assert_eq!(jurisdiction("US-CA").map(|row| row.name.as_str()), Some("California"));
    }

    #[test]
    fn unknown_places_get_the_stricter_rule() {
        assert_eq!(consent_rule("AU-XX"), consent_rule("AU"), "the country row");
        assert_eq!(consent_rule("ZZ"), ConsentRule::AllParty);
        assert_eq!(consent_rule(JURISDICTION_UNSET), ConsentRule::AllParty);
    }

    #[test]
    fn the_notice_can_be_made_stricter_never_looser() {
        use MeetingNoticeLevel::{AlwaysAsk, ByJurisdiction};
        assert_eq!(meeting_notice("US-NY", ByJurisdiction), MeetingNotice::Reminder);
        assert_eq!(meeting_notice("US-NY", AlwaysAsk), MeetingNotice::Banner);
        assert_eq!(meeting_notice("US-CA", ByJurisdiction), MeetingNotice::Banner);
        assert_eq!(meeting_notice("US-CA", AlwaysAsk), MeetingNotice::Banner);
    }
}
