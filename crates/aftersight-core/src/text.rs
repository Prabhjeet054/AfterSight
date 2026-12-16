//! Characters that must not reach a model's prompt (Phase 1 Prompt 22).
//!
//! Shared by the chat engine's context builder and answer validator
//! (`aftersight-llm`) and the `aftersight mcp` wrapper (`aftersight-cli`),
//! so both strip the same set. evals/injection checks it.

/// Characters that change how text reads, or carry data, without being
/// seen: C0/C1 controls; zero-width and joiner characters; bidirectional
/// marks, embeddings, overrides and isolates; line and paragraph
/// separators; Unicode tag characters (U+E0000 block, "ASCII smuggling");
/// variation selectors (U+FE00.., U+E0100..), which can encode bytes after
/// any character; Hangul and other fillers; and invisible format
/// characters such as the soft hyphen, the combining grapheme joiner,
/// interlinear annotation marks and musical-notation format controls.
///
/// Newline and tab are controls too; callers that keep them check first.
#[must_use]
pub const fn invisible(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{00ad}'
                | '\u{034f}'
                | '\u{061c}'
                | '\u{115f}'
                | '\u{1160}'
                | '\u{17b4}'
                | '\u{17b5}'
                | '\u{180b}'..='\u{180f}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff9}'..='\u{fffb}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e007f}'
                | '\u{e0100}'..='\u{e01ef}'
        )
}

/// Bidirectional embeddings, overrides, isolates and marks: they can make
/// text read differently from how it is stored.
#[must_use]
pub const fn bidi_control(ch: char) -> bool {
    matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' | '\u{061c}')
}

#[cfg(test)]
mod tests {
    use super::{bidi_control, invisible};

    #[test]
    fn the_hidden_set_covers_smuggling_and_keeps_text() {
        for ch in [
            '\u{200b}',
            '\u{202e}',
            '\u{2066}',
            '\u{e0041}',
            '\u{e0100}',
            '\u{fe0f}',
            '\u{3164}',
            '\u{2028}',
            '\u{1b}',
            '\u{85}',
        ] {
            assert!(invisible(ch), "{ch:?}");
        }
        for ch in ['a', 'é', '中', '🙂', ' ', 'а', '\u{301}'] {
            assert!(!invisible(ch), "{ch:?}");
        }
        assert!(bidi_control('\u{202e}') && !bidi_control('\u{200b}'));
        assert!(['\u{202a}', '\u{2069}', '\u{200e}'].iter().all(|ch| invisible(*ch)));
    }
}
