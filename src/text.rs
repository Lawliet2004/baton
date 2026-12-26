//! Helpers for putting untrusted text on a single summary line.

/// Collapses whitespace and escapes characters that could fake a new line or
/// reorder the text around them. File names and goals come from the repo, so
/// they must not be able to imitate other parts of the summary.
pub fn clean(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for word in input.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        push_escaped(&mut out, word);
    }
    out
}

/// Escapes hidden characters and leaves everything else as it is.
pub fn escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    push_escaped(&mut out, input);
    out
}

/// Prepares program output or a diff for display: drops colour codes and
/// escapes other hidden characters, but keeps lines and tabs.
pub fn clean_block(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' | '\t' => out.push(c),
            '\r' => {}
            '\u{1b}' if chars.peek() == Some(&'[') => {
                chars.next();
                // Parameters, then one final letter or symbol.
                while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {}
            }
            _ => push_escaped(&mut out, c.encode_utf8(&mut [0; 4])),
        }
    }
    out
}

/// The last lines that fit in `max` characters, and how many lines were left out.
pub fn tail(text: &str, max_lines: usize, max: usize) -> (String, usize) {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let mut start = lines.len();
    let mut size = 0;
    while start > 0 && lines.len() - start < max_lines {
        size += lines[start - 1].chars().count() + 1;
        if size > max {
            break;
        }
        start -= 1;
    }
    if start == lines.len() && start > 0 {
        // Even the last line alone is too long, so keep its end.
        return (shorten_start(lines[start - 1], max), start - 1);
    }
    (lines[start..].join("\n"), start)
}

/// Like `clean`, but keeps every character visible, because whitespace in a
/// path is significant. Quotes the path if it would be ambiguous in a list.
pub fn clean_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    push_escaped(&mut out, path);
    if out.contains([' ', ',', '"']) {
        format!("\"{}\"", out.replace('"', "\\\""))
    } else {
        out
    }
}

fn push_escaped(out: &mut String, input: &str) {
    for c in input.chars() {
        let deceptive = matches!(c,
            '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}');
        if c.is_control() || deceptive {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
}

/// Keeps at most `max` characters, ending in `…` when cut. Returns the text
/// and how many characters were removed.
pub fn shorten(input: &str, max: usize) -> (String, usize) {
    let len = input.chars().count();
    if len <= max {
        return (input.to_string(), 0);
    }
    let keep = max.saturating_sub(1);
    let mut out: String = input.chars().take(keep).collect();
    if max > 0 {
        out.push('…');
    }
    (out, len - keep)
}

/// Keeps the end of the text, which for a path is the informative part.
pub fn shorten_start(input: &str, max: usize) -> String {
    let len = input.chars().count();
    if len <= max || max == 0 {
        return input.chars().take(max).collect();
    }
    let tail: String = input.chars().skip(len - (max - 1)).collect();
    format!("…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_text_stays_on_one_line() {
        assert_eq!(clean("a\nCHECKS  passed\t b"), "a CHECKS passed b");
        assert_eq!(clean("a\u{1b}[31m"), "a\\u{1b}[31m");
        assert_eq!(clean_path("a\nb.rs"), "a\\nb.rs");
        assert_eq!(clean_path("a\u{202e}b"), "a\\u{202e}b");
        assert_eq!(clean_path("my file.rs"), "\"my file.rs\"");
    }

    #[test]
    fn blocks_keep_lines_and_lose_colour() {
        assert_eq!(
            clean_block("\u{1b}[1;31mred\u{1b}[0m\r\n\tx\u{8}"),
            "red\n\tx\\u{8}"
        );
        assert_eq!(tail("a\nb\nc\n", 2, 100), ("b\nc".to_string(), 1));
        assert_eq!(tail("a\nbbbbbb", 5, 4), ("…bbb".to_string(), 1));
        assert_eq!(tail("", 5, 4), (String::new(), 0));
    }

    #[test]
    fn shortening_counts_characters_not_bytes() {
        assert_eq!(shorten("日本語テキスト", 4), ("日本語…".to_string(), 4));
        assert_eq!(shorten("abc", 3), ("abc".to_string(), 0));
        assert_eq!(shorten("abc", 0), (String::new(), 3));
        assert_eq!(shorten_start("src/long/name.rs", 8), "…name.rs");
    }
}
