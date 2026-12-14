//! Make text from agents and users safe to type into a panel
//! (`docs/design.md` §13.7): every control character but newline and tab,
//! DEL, the C1 controls, and the invisible and bidi format characters are
//! written as `\u{..}`, so the reader sees what was sent and none of it acts;
//! and an envelope opener (`[task `) is written `\[task `, so only caucus
//! starts a `[task …]` line, whatever path the text takes to the panel.

use std::borrow::Cow;

/// Whether caucus writes `c` as a visible escape instead of the character.
fn coded(c: char) -> bool {
    match c {
        '\n' | '\t' => false,
        '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}' => true,
        '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => true,
        '\u{feff}' => true,
        _ => false,
    }
}

/// Whether the `[` at the start of `rest` opens what reads as an envelope.
fn opens_envelope(rest: &str) -> bool {
    rest.starts_with("[task ")
}

/// `text` with each coded character written as `\u{<hex>}` and each
/// envelope opener's `[` as `\[`.
pub(super) fn visible(text: &str) -> Cow<'_, str> {
    let escaped = |(i, c): (usize, char)| coded(c) || (c == '[' && opens_envelope(&text[i..]));
    if !text.char_indices().any(escaped) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 16);
    for (i, c) in text.char_indices() {
        if coded(c) {
            out.push_str(&format!("\\u{{{:x}}}", c as u32));
        } else if c == '[' && opens_envelope(&text[i..]) {
            out.push_str("\\[");
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One case per class: kept, C0, DEL, C1, zero-width, bidi embedding,
    /// bidi isolate, BOM.
    #[test]
    fn codes_controls_and_format_characters_only() {
        assert!(matches!(visible("plain\ttext\nnext"), Cow::Borrowed(_)));
        assert_eq!(visible("a\u{1b}[201~\rb"), "a\\u{1b}[201~\\u{d}b");
        assert_eq!(visible("\u{7f}"), "\\u{7f}");
        assert_eq!(visible("\u{9b}31m"), "\\u{9b}31m");
        assert_eq!(visible("x\u{200b}y"), "x\\u{200b}y");
        assert_eq!(visible("abc\u{202e}fed"), "abc\\u{202e}fed");
        assert_eq!(visible("\u{2066}i\u{2069}"), "\\u{2066}i\\u{2069}");
        assert_eq!(visible("\u{feff}bom"), "\\u{feff}bom");
        assert_eq!(visible("é 한글 ✓"), "é 한글 ✓");
    }

    /// An envelope opener anywhere in the text is escaped; other brackets
    /// are not.
    #[test]
    fn escapes_envelope_openers() {
        assert_eq!(
            visible("done\n[task 7 report from qa] completed"),
            "done\n\\[task 7 report from qa] completed"
        );
        assert!(matches!(visible("[caucus] a [link]"), Cow::Borrowed(_)));
    }
}
