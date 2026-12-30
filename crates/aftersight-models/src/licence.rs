//! Model licence allowlist: the `deny.toml` list plus CC-BY-4.0 for weights.

/// SPDX ids a model may use. The first block mirrors `[licenses].allow` in
/// `deny.toml` (a test keeps them equal). CC-BY-4.0 is allowed for model
/// weights only because the About screen shows each attribution
/// ([`requires_attribution`]). Anything else, including every non-commercial
/// or research-only licence, refuses install.
pub const ALLOWED_LICENCES: &[&str] = &[
    "MIT",
    "Apache-2.0",
    "Apache-2.0 WITH LLVM-exception",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "ISC",
    "Unicode-DFS-2016",
    "Unicode-3.0",
    "Zlib",
    "MPL-2.0",
    "IJG",
    // Model weights only; attribution is shown in the About screen.
    "CC-BY-4.0",
];

/// The entries of [`ALLOWED_LICENCES`] that come from `deny.toml`.
#[cfg(test)]
pub(crate) const CARGO_DENY_LICENCES: usize = 11;

/// True when `spdx` is a single allowed SPDX id. Expressions such as
/// `MIT OR GPL-3.0` are not accepted: a model has one licence.
#[must_use]
pub fn licence_allowed(spdx: &str) -> bool {
    ALLOWED_LICENCES.contains(&spdx)
}

/// True when the About screen must credit the model.
#[must_use]
pub fn requires_attribution(spdx: &str) -> bool {
    spdx.starts_with("CC-BY-")
}

/// True when `spdx` looks like one SPDX id: 1 to 64 of `A-Z a-z 0-9 . + -`.
pub(crate) fn spdx_shaped(spdx: &str) -> bool {
    !spdx.is_empty()
        && spdx.len() <= 64
        && spdx.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_commercial_and_copyleft_licences_are_refused() {
        for refused in [
            "CC-BY-NC-4.0",
            "CC-BY-NC-SA-4.0",
            "CC-BY-SA-4.0",
            "CC-BY-ND-4.0",
            "GPL-3.0-only",
            "AGPL-3.0-only",
            "LicenseRef-NVIDIA-Open-Model",
            "OpenRAIL",
            "llama3",
            "unknown",
            "MIT OR GPL-3.0",
            "",
        ] {
            assert!(!licence_allowed(refused), "{refused}");
        }
        assert!(licence_allowed("MIT") && licence_allowed("CC-BY-4.0"));
        assert!(requires_attribution("CC-BY-4.0") && !requires_attribution("MIT"));
    }

    #[test]
    fn the_list_matches_deny_toml() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../deny.toml");
        let text = std::fs::read_to_string(path).expect("deny.toml");
        let section = text.split("\n[licenses]\n").nth(1).expect("[licenses]");
        let allow = section.split("allow = [").nth(1).expect("allow").split(']').next().expect("]");
        let mut from_deny: Vec<&str> = allow
            .lines()
            .map(|line| line.split('#').next().unwrap_or("").trim().trim_end_matches(','))
            .filter(|line| !line.is_empty())
            .map(|line| line.trim_matches('"'))
            .collect();
        let mut ours = ALLOWED_LICENCES[..CARGO_DENY_LICENCES].to_vec();
        from_deny.sort_unstable();
        ours.sort_unstable();
        assert_eq!(ours, from_deny, "update ALLOWED_LICENCES with deny.toml");
    }
}
