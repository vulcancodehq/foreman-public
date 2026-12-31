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
    bounded(text, "_-./:")
}

/// Accepts a model ID, which is a code that can name a preset such as `@preset/x`.
pub fn model_id(text: &str) -> Option<String> {
    bounded(text, "_-./:@")
}

fn bounded(text: &str, punctuation: &str) -> Option<String> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || punctuation.contains(c);
    let fits = !text.is_empty() && text.len() <= 64 && text.chars().all(allowed);
    (fits && redact_secrets(text, &[]) == text).then(|| text.to_owned())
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

    #[test]
    fn only_a_model_id_can_name_a_preset() {
        let preset = "@preset/deepseek-only";
        assert_eq!(code(preset), None);
        for id in [preset, "qwen/qwen3:free"] {
            assert_eq!(model_id(id).as_deref(), Some(id));
        }
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        for refused in ["", "two words", "a\u{1b}", token, &"a".repeat(65)] {
            assert_eq!((code(refused), model_id(refused)), (None, None));
        }
    }
}
