//! Gate decisions that do not touch pixels.

use crate::event::SkipReason;
use crate::model::{AxSnapshot, PipelineConfig};
use crate::state::CaptureState;

/// Flags the gate reads before it asks for pixels.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy)]
pub struct SystemFlags {
    /// The session is locked.
    pub locked: bool,
    /// The user or an agent paused capture.
    pub paused: bool,
    /// The machine is asleep.
    pub sleeping: bool,
    /// Free space is below the stop threshold.
    pub disk_blocked: bool,
}

/// A skip that is known before the accessibility tree or the screen is read.
#[must_use]
pub fn system_skip(
    state: CaptureState,
    config: &PipelineConfig,
    flags: SystemFlags,
) -> Option<SkipReason> {
    if !config.enabled || matches!(state, CaptureState::Stopped(_)) {
        return Some(SkipReason::Disabled);
    }
    if matches!(state, CaptureState::Faulted(_)) {
        return Some(SkipReason::Faulted);
    }
    if flags.disk_blocked {
        return Some(SkipReason::Disk);
    }
    if flags.sleeping {
        return Some(SkipReason::Sleeping);
    }
    if flags.locked && config.pause_on_lock {
        return Some(SkipReason::Locked);
    }
    if flags.paused || matches!(state, CaptureState::Paused) {
        return Some(SkipReason::Paused);
    }
    None
}

/// A skip that uses the accessibility snapshot and still happens before a grab.
#[must_use]
pub fn metadata_skip(config: &PipelineConfig, snapshot: &AxSnapshot) -> Option<SkipReason> {
    if snapshot.contains_secure_field {
        return Some(SkipReason::SecureField);
    }
    if config.skip_private && snapshot.is_private_window {
        return Some(SkipReason::PrivateWindow);
    }
    if config.excluded_bundles.iter().any(|bundle| bundle == &snapshot.bundle_id) {
        return Some(SkipReason::Excluded);
    }
    if let Some(title) = snapshot.window_title.as_deref() {
        if config.excluded_title_globs.iter().any(|pattern| glob_match(pattern, title)) {
            return Some(SkipReason::Excluded);
        }
    }
    None
}

/// `*` matches any sequence and `?` matches one byte. Other bytes match exactly.
#[must_use]
pub fn glob_match(pattern: &str, text: &str) -> bool {
    glob_at(pattern.as_bytes(), text.as_bytes())
}

fn glob_at(pattern: &[u8], text: &[u8]) -> bool {
    let mut pattern_index = 0;
    let mut text_index = 0;
    let mut star_pattern = None;
    let mut star_text = 0;
    while text_index < text.len() {
        if pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
            star_pattern = Some(pattern_index);
            star_text = text_index;
            pattern_index += 1;
        } else if pattern_index < pattern.len()
            && (pattern[pattern_index] == b'?' || pattern[pattern_index] == text[text_index])
        {
            pattern_index += 1;
            text_index += 1;
        } else if let Some(star) = star_pattern {
            pattern_index = star + 1;
            star_text += 1;
            text_index = star_text;
        } else {
            return false;
        }
    }
    while pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
        pattern_index += 1;
    }
    pattern_index == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::glob_match;

    #[test]
    fn globs_match_titles() {
        assert!(glob_match("*1Password*", "Password — 1Password"));
        assert!(!glob_match("Safari", "Safari Private"));
        assert!(glob_match("Sa?ari", "Safari"));
    }
}
