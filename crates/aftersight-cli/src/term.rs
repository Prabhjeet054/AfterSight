//! Terminal output that cannot be hijacked by captured text, and confirmation prompts.

use std::io::{BufRead, IsTerminal, Write};

use crate::exit::{Exit, Failure};

/// Captured text for a terminal: control characters, escape sequences, and
/// bidi overrides become `?`, and the result is cut to `max` characters.
#[must_use]
pub fn clean(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max * 4));
    for (count, ch) in text.chars().enumerate() {
        if count == max {
            out.push('…');
            break;
        }
        let unsafe_char = ch.is_control()
            || matches!(ch, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
        out.push(if unsafe_char { '?' } else { ch });
    }
    out
}

/// Asks on stderr and reads one line from stdin. `Ok(true)` only for `expected`.
///
/// Refuses with exit 2 when stdin is not a terminal: scripts pass `--yes`.
pub fn confirm(question: &str, expected: &str) -> Result<bool, Failure> {
    if !std::io::stdin().is_terminal() {
        return Err(Failure::usage("refusing to continue without confirmation")
            .with_fix("stdin is not a terminal. Pass --yes to confirm."));
    }
    let mut stderr = std::io::stderr().lock();
    let _ = write!(stderr, "{question} Type `{expected}` to continue: ");
    let _ = stderr.flush();
    let mut answer = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut answer)
        .map_err(|_| Failure::new(Exit::Error, "could not read the confirmation"))?;
    Ok(answer.trim() == expected)
}

#[cfg(test)]
mod tests {
    use super::clean;

    #[test]
    fn escape_sequences_and_bidi_overrides_are_neutralised() {
        assert_eq!(clean("ok\x1b[31mred\x07", 100), "ok?[31mred?");
        assert_eq!(clean("a\nb\rc\td", 100), "a?b?c?d");
        assert_eq!(clean("x\u{202E}y\u{2066}z", 100), "x?y?z");
        assert_eq!(clean("abcdef", 3), "abc…");
        assert_eq!(clean("héllo", 10), "héllo");
    }
}
