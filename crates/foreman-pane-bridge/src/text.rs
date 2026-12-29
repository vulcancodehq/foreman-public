use foreman_protocol::redact::{neutralize_controls, redact_secrets};

/// Longest displayed text of one log line.
pub const MAX_DISPLAY_BYTES: usize = 4096;

/// Cuts `text` to at most `max` bytes without splitting a character.
pub fn cut(text: &str, max: usize) -> &str {
    &text[..text.floor_char_boundary(max)]
}

/// Makes control characters inert, then cuts the result to at most `max` bytes.
pub fn clean(text: &str, max: usize) -> String {
    cut(&neutralize_controls(text), max).to_owned()
}

/// Accepts short machine codes and rejects prose and recognizable credentials.
pub fn code(text: &str) -> Option<String> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':');
    let is_code = !text.is_empty() && text.len() <= 64 && text.chars().all(allowed);
    (is_code && redact_secrets(text, &[]) == text).then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_neutralized_and_cut_between_characters() {
        assert_eq!(
            clean("a\u{1b}]52;c;x\u{7}\u{202e}", 80),
            "a␛]52;c;x␇\u{fffd}"
        );
        assert_eq!(clean("ééé", 5), "éé");
        assert_eq!(clean("\u{1b}\u{1b}", 4), "␛");
    }
}
