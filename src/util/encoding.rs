/// Escape the five HTML-significant characters. Shared by the admin UI error
/// pages and HTML email bodies so neither carries its own copy.
pub fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// Replace control characters with spaces, for untrusted text printed to a terminal.
pub fn strip_control(s: &str) -> String {
    s.replace(char::is_control, " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_control_replaces_escape_sequences_and_newlines() {
        assert_eq!(
            strip_control("a\x1b[2Jb\x1b]52;c;eA==\x07c\nd\u{9b}e\x7ff"),
            "a [2Jb ]52;c;eA== c d e f"
        );
        assert_eq!(strip_control("prod é ✓"), "prod é ✓");
    }
}
