//! The single tokenization rule for full-text search.
//!
//! SQLite's `unicode61` tokenizer treats a whole run of CJK characters as one
//! token, so substring searches never match. Scripts written without spaces
//! are therefore split into one token per character, both when text is indexed
//! ([`index_text`]) and when a query is built ([`match_query`]). A CJK word in
//! a query becomes an FTS5 phrase of single-character tokens, which is an exact
//! substring match. Other text is left alone, so Porter stemming still applies.
//!
//! Fullwidth digits and Latin letters (`ＡＰＩ`, `１０`), common in Japanese
//! text, are folded to ASCII on both sides so they match their halfwidth forms.
//! Fullwidth symbols are not folded: the tokenizer already treats them as
//! separators, and folding them in a query would turn `＂` or `＊` into syntax.

use std::borrow::Cow;

/// Characters from scripts that are written without spaces between words.
fn is_unspaced_script(c: char) -> bool {
    matches!(c,
        '\u{3005}'..='\u{3007}' // 々 〆 〇
        | '\u{3031}'..='\u{3035}' // 〱 〲 〳 〴 〵
        | '\u{303B}' // 〻
        | '\u{3040}'..='\u{30FF}' // Hiragana, Katakana
        | '\u{31F0}'..='\u{31FF}' // Katakana Phonetic Extensions
        | '\u{3400}'..='\u{4DBF}' // CJK Extension A
        | '\u{4E00}'..='\u{9FFF}' // CJK Unified Ideographs
        | '\u{AC00}'..='\u{D7AF}' // Hangul syllables
        | '\u{F900}'..='\u{FAFF}' // CJK Compatibility Ideographs
        | '\u{FF66}'..='\u{FF9F}' // Halfwidth Katakana
        | '\u{20000}'..='\u{2FA1F}' // CJK Extension B and later, Compatibility Supplement
        | '\u{30000}'..='\u{323AF}' // CJK Extensions G, H
    )
}

/// Fullwidth digits and Latin letters (U+FF10-FF19, FF21-FF3A, FF41-FF5A).
fn is_fullwidth_alnum(c: char) -> bool {
    matches!(c, '\u{FF10}'..='\u{FF19}' | '\u{FF21}'..='\u{FF3A}' | '\u{FF41}'..='\u{FF5A}')
}

/// Map a fullwidth digit or Latin letter to ASCII; other characters unchanged.
fn fold_fullwidth(c: char) -> char {
    if is_fullwidth_alnum(c) {
        char::from_u32(c as u32 - 0xFEE0).unwrap_or(c)
    } else {
        c
    }
}

/// Text to store in the FTS index: each CJK character becomes its own token
/// and fullwidth alphanumerics become ASCII.
pub fn index_text(s: &str) -> Cow<'_, str> {
    if !s
        .chars()
        .any(|c| is_unspaced_script(c) || is_fullwidth_alnum(c))
    {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() * 2);
    for c in s.chars() {
        if is_unspaced_script(c) {
            out.push(' ');
            out.push(c);
            out.push(' ');
        } else {
            out.push(fold_fullwidth(c));
        }
    }
    Cow::Owned(out)
}

/// Build an FTS5 MATCH expression from a user query.
///
/// Fullwidth alphanumerics are folded first, so the query means the same as
/// if it had been typed in halfwidth (`ＯＲ` acts as `OR`).
pub fn match_query(query: &str) -> String {
    let folded: String = query.chars().map(fold_fullwidth).collect();
    let escaped = escape_fts_query(&folded);
    let mut out = String::with_capacity(escaped.len() * 2);
    let mut in_quote = false;
    let mut in_run = false; // inside an unquoted CJK run we opened a phrase for
    for c in escaped.chars() {
        let cjk = is_unspaced_script(c);
        if in_run && !cjk {
            out.push('"');
            in_run = false;
            // FTS5 reads `""` as an escaped quote, which would join this
            // phrase and the next quoted string into one phrase.
            if c == '"' {
                out.push(' ');
            }
        }
        if c == '"' {
            in_quote = !in_quote;
            out.push(c);
        } else if cjk && in_quote {
            out.push(' ');
            out.push(c);
            out.push(' ');
        } else if cjk {
            if in_run {
                out.push(' ');
            } else {
                // Same as above, for a quoted string just before the run.
                if out.ends_with('"') {
                    out.push(' ');
                }
                out.push('"');
                in_run = true;
            }
            out.push(c);
        } else {
            out.push(c);
        }
    }
    if in_run {
        out.push('"');
    }
    out
}

/// Build an FTS5 MATCH expression for an index written by a release before
/// per-character tokenization, the way those releases did.
pub fn legacy_match_query(query: &str) -> String {
    escape_fts_query(query)
}

/// Escape a query string for safe use in FTS5 MATCH.
/// Wraps each token in double quotes to prevent FTS5 operator interpretation.
fn escape_fts_query(query: &str) -> String {
    // If the user already used explicit FTS5 syntax (AND, OR, NOT, quotes), pass through
    if query.contains('"')
        || query.contains(" AND ")
        || query.contains(" OR ")
        || query.contains(" NOT ")
    {
        return query.to_string();
    }
    // Otherwise, quote each whitespace-separated token
    query
        .split_whitespace()
        .map(|token| format!("\"{}\"", token.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_token_is_spaced_per_character() {
        assert_eq!(match_query("預算"), "\" 預  算 \"");
        assert_eq!(match_query("SRM預算"), "\"SRM 預  算 \"");
    }

    #[test]
    fn latin_query_is_unchanged() {
        assert_eq!(match_query("running fast"), "\"running\" \"fast\"");
    }

    #[test]
    fn explicit_syntax_wraps_unquoted_cjk_runs_as_phrases() {
        assert_eq!(match_query("預算 OR 月結"), "\"預 算\" OR \"月 結\"");
        assert_eq!(match_query("foo AND 預算"), "foo AND \"預 算\"");
    }

    #[test]
    fn explicit_quotes_are_spaced_not_double_wrapped() {
        assert_eq!(match_query("\"預算\" OR x"), "\" 預  算 \" OR x");
    }

    #[test]
    fn cjk_run_next_to_a_quoted_string_stays_a_separate_phrase() {
        for (query, expected) in [
            ("\"docker\"設定", "\"docker\" \"設 定\""),
            ("設定\"docker\"", "\"設 定\" \"docker\""),
            ("預算\"foo\"", "\"預 算\" \"foo\""),
            ("\"a\"設定\"b\"", "\"a\" \"設 定\" \"b\""),
            ("\"設定\"変更", "\" 設  定 \" \"変 更\""),
            ("\"docker\" 設定", "\"docker\" \"設 定\""),
            // Without CJK the query passes through as before.
            ("foo\"bar\"", "foo\"bar\""),
            ("\"a\"\"b\"", "\"a\"\"b\""),
        ] {
            assert_eq!(match_query(query), expected, "query: {query}");
        }
    }

    #[test]
    fn empty_query_stays_empty() {
        assert_eq!(match_query("  "), "");
    }

    #[test]
    fn index_text_borrows_when_no_cjk() {
        assert!(matches!(index_text("plain ascii text"), Cow::Borrowed(_)));
        assert!(matches!(index_text("héllo wörld"), Cow::Borrowed(_)));
    }

    #[test]
    fn index_text_spaces_each_cjk_character() {
        let t = index_text("SRM預算ok");
        assert_eq!(
            t.split_whitespace().collect::<Vec<_>>(),
            ["SRM", "預", "算", "ok"]
        );
        let t = index_text("設定を変更");
        assert_eq!(t.split_whitespace().count(), 5);
    }

    #[test]
    fn index_text_splits_japanese_marks_and_rare_kana() {
        for (text, tokens) in [
            ("人々test", &["人", "々", "test"][..]),
            ("ｶﾀﾛｸﾞ", &["ｶ", "ﾀ", "ﾛ", "ｸ", "ﾞ"][..]),
            ("ㇰㇱ", &["ㇰ", "ㇱ"][..]),
            ("𠮷𠮷", &["𠮷", "𠮷"][..]),
            ("𰀀𰀁の\u{31350}", &["𰀀", "𰀁", "の", "\u{31350}"][..]),
            ("ＡＰＩを使う", &["API", "を", "使", "う"][..]),
            ("Ｒ６ＥＸＣＥＬ１０", &["R6EXCEL10"][..]),
        ] {
            assert_eq!(
                index_text(text).split_whitespace().collect::<Vec<_>>(),
                tokens
            );
        }
    }

    #[test]
    fn index_text_splits_iteration_marks() {
        for (text, tokens) in [
            ("時〻test", &["時", "〻", "test"][..]),
            ("いろ〱ok", &["い", "ろ", "〱", "ok"][..]),
            ("〲a", &["〲", "a"][..]),
            ("x〳〵y", &["x", "〳", "〵", "y"][..]),
            ("〴b", &["〴", "b"][..]),
        ] {
            assert_eq!(
                index_text(text).split_whitespace().collect::<Vec<_>>(),
                tokens
            );
        }
        assert_eq!(match_query("時〻"), "\" 時  〻 \"");
    }

    #[test]
    fn fullwidth_alphanumerics_fold_to_ascii() {
        assert_eq!(index_text("ＡＢＣｘｙｚ０９"), "ABCxyz09");
        // Fullwidth symbols and the ideographic space are left alone.
        assert_eq!(index_text("Ａ＃＂\u{3000}"), "A＃＂\u{3000}");
        assert_eq!(match_query("ＡＰＩ"), "\"API\"");
        assert_eq!(match_query("ＡＰＩ設定"), "\"API 設  定 \"");
        assert_eq!(match_query("ｒｕｓｔ ＯＲ ｐｙｔｈｏｎ"), "rust OR python");
    }
}
