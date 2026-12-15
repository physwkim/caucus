//! Make text from agents and users safe to type into a panel
//! (`docs/design.md` §13.7): every control character but newline and tab,
//! DEL, the C1 controls, every format character (Unicode Cf: the invisible
//! and bidi ones) and the line and paragraph separators are written as
//! `\u{..}`, so the reader sees what was sent and none of it acts;
//! and an envelope opener (`[task` in any case, after any whitespace) is
//! written `\[task`, so only caucus starts a `[task …]` line, whatever path
//! the text takes to the panel.

use std::borrow::Cow;

/// Whether caucus writes `c` as a visible escape instead of the character.
fn coded(c: char) -> bool {
    match c {
        '\n' | '\t' => false,
        '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}' => true,
        // General categories Cf, Zl and Zp as of Unicode 15.0: one rule, not
        // a list of the ones known to be abused.
        '\u{ad}'
        | '\u{600}'..='\u{605}'
        | '\u{61c}'
        | '\u{6dd}'
        | '\u{70f}'
        | '\u{890}'..='\u{891}'
        | '\u{8e2}'
        | '\u{180e}'
        | '\u{200b}'..='\u{200f}'
        | '\u{2028}'..='\u{202e}'
        | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{206f}'
        | '\u{feff}'
        | '\u{fff9}'..='\u{fffb}'
        | '\u{110bd}'
        | '\u{110cd}'
        | '\u{13430}'..='\u{1343f}'
        | '\u{1bca0}'..='\u{1bca3}'
        | '\u{1d173}'..='\u{1d17a}'
        | '\u{e0001}'
        | '\u{e0020}'..='\u{e007f}' => true,
        _ => false,
    }
}

/// Whether the `[` at the start of `rest` opens what reads as an envelope:
/// `task` in any case after any whitespace, whatever follows, since a reader
/// takes `[Task`, `[task<TAB>` or `[ task` for the same header.
fn opens_envelope(rest: &str) -> bool {
    let after = rest[1..].trim_start();
    after
        .get(..4)
        .is_some_and(|word| word.eq_ignore_ascii_case("task"))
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
    /// bidi isolate, BOM, and the rest of Cf, Zl and Zp: Arabic letter mark,
    /// word joiner, soft hyphen, line separator, tag characters.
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
        assert_eq!(visible("a\u{61c}b"), "a\\u{61c}b");
        assert_eq!(visible("a\u{2060}b"), "a\\u{2060}b");
        assert_eq!(visible("a\u{ad}b"), "a\\u{ad}b");
        assert_eq!(visible("a\u{2028}b\u{2029}"), "a\\u{2028}b\\u{2029}");
        assert_eq!(visible("\u{e0041}\u{e007f}"), "\\u{e0041}\\u{e007f}");
        assert_eq!(visible("é 한글 ✓"), "é 한글 ✓");
    }

    /// An envelope opener anywhere in the text is escaped, in any case and
    /// after any whitespace; other brackets are not.
    #[test]
    fn escapes_envelope_openers() {
        assert_eq!(
            visible("done\n[task 7 report from qa] completed"),
            "done\n\\[task 7 report from qa] completed"
        );
        for opener in [
            "[Task 7",
            "[TASK 7",
            "[task\t7",
            "[task\u{a0}7",
            "[ task 7",
            "[task:7",
        ] {
            assert!(visible(opener).starts_with("\\["), "{opener}");
        }
        assert!(matches!(visible("[caucus] a [link] [ta"), Cow::Borrowed(_)));
    }
}
