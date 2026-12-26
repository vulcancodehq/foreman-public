//! The status sequence that `hc` 0.1.23 reads from the output of a terminal:
//! `ESC ] 7501 ; <field>:<field>... ESC \`.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use crate::model::{AgentState, BlockedKind};
use crate::text::{clean, cut};

pub const MAX_FRAME_BYTES: usize = 512;
pub const MAX_TITLE_BYTES: usize = 80;
pub const MAX_MESSAGE_BYTES: usize = 140;

const START: &str = "\x1b]7501;";
const END: &str = "\x1b\\";
const APP: &str = "foreman";

/// Removes the status. `hc` ignores a bare `clear`.
pub fn clear() -> String {
    format!("{START}state=clear{END}")
}

/// Encodes a status in at most [`MAX_FRAME_BYTES`]. The message gives way before the title.
pub fn status(
    state: AgentState,
    kind: Option<BlockedKind>,
    title: &str,
    message: &str,
    progress: Option<u8>,
) -> String {
    let mut head = format!("{START}state={}:app={APP}", state.as_str());
    if let Some(kind) = kind.filter(|_| state == AgentState::Blocked) {
        head.push_str(&format!(":kind={}", kind.as_str()));
    }
    if let Some(progress) = progress {
        head.push_str(&format!(":progress={}", progress.min(100)));
    }
    let mut room = MAX_FRAME_BYTES - head.len() - END.len();
    let title = field(":title=", &clean(title, MAX_TITLE_BYTES), room);
    room -= title.len();
    let message = field(":msg=", &clean(message, MAX_MESSAGE_BYTES), room);
    format!("{head}{title}{message}{END}")
}

/// Encodes as much of `text` as fits in `room` bytes.
fn field(name: &str, text: &str, room: usize) -> String {
    let fits = room.saturating_sub(name.len()) / 4 * 3;
    let text = cut(text, fits);
    if text.is_empty() {
        return String::new();
    }
    format!("{name}{}", STANDARD.encode(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded(frame: &str, name: &str) -> Option<String> {
        let body = frame.strip_prefix(START)?.strip_suffix(END)?;
        let value = body.split(':').find_map(|f| f.strip_prefix(name))?;
        String::from_utf8(STANDARD.decode(value).ok()?).ok()
    }

    #[test]
    fn frames_follow_the_wire_format() {
        assert_eq!(clear(), "\x1b]7501;state=clear\x1b\\");
        assert_eq!(
            status(AgentState::Working, None, "T", "hi", Some(0)),
            "\x1b]7501;state=working:app=foreman:progress=0:title=VA==:msg=aGk=\x1b\\"
        );
        let question = Some(BlockedKind::Question);
        assert_eq!(
            status(AgentState::Blocked, question, "", "", None),
            "\x1b]7501;state=blocked:app=foreman:kind=question\x1b\\"
        );
        assert_eq!(
            status(AgentState::Done, question, "", "", Some(200)),
            "\x1b]7501;state=done:app=foreman:progress=100\x1b\\"
        );
    }

    #[test]
    fn controls_are_inert_before_the_encoding_hides_them() {
        let attack = "x\x1b]52;c;QQ==\x07\u{9b}\u{7f}\u{202e}\x1b]7577;y\x1b\\";
        let frame = status(AgentState::Working, None, attack, attack, None);
        for name in ["title=", "msg="] {
            let text = decoded(&frame, name).unwrap();
            assert!(!text.contains(char::is_control), "{text:?}");
            assert!(!text.contains('\u{202e}'), "{text:?}");
            assert!(text.starts_with("x␛]52;"), "{text:?}");
        }
    }

    #[test]
    fn frames_stay_within_the_cap_on_character_boundaries() {
        for text in ["é", "a", "🦀", "\x1b"] {
            let long = text.repeat(400);
            let question = Some(BlockedKind::Permission);
            let frame = status(AgentState::Blocked, question, &long, &long, Some(100));
            assert!(frame.len() <= MAX_FRAME_BYTES, "{}", frame.len());
            let title = decoded(&frame, "title=").unwrap();
            let message = decoded(&frame, "msg=").unwrap();
            assert!(title.len() <= MAX_TITLE_BYTES && title.len() > MAX_TITLE_BYTES - 4);
            assert!(message.len() <= MAX_MESSAGE_BYTES && message.len() > 100);
        }
        let short = field(":msg=", &"a".repeat(140), 20);
        assert_eq!(short, format!(":msg={}", STANDARD.encode("a".repeat(9))));
        assert_eq!(field(":msg=", "a", 5), "");
    }
}
