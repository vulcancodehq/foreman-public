//! Terminal control sequences that `hc` 0.1.23 reads from a pane's output:
//! OSC 2 window titles (`ESC ] 2 ; <title> ESC \`) and OSC 7501 status frames
//! (`ESC ] 7501 ; <field>:<field>... ESC \`).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use crate::model::AgentState;
use crate::text::{clean, cut};
use crate::wire::StateUpdate;

pub const MAX_FRAME_BYTES: usize = 512;
pub const MAX_TITLE_BYTES: usize = 80;
pub const MAX_MESSAGE_BYTES: usize = 140;

const START: &str = "\x1b]7501;";
const TITLE_START: &str = "\x1b]2;";
const END: &str = "\x1b\\";

/// Encodes an OSC 2 terminal title (`ESC ] 2 ; <title> ESC \`). Empty titles emit nothing.
pub fn window_title(title: &str) -> String {
    let text = clean(title.trim(), MAX_TITLE_BYTES);
    let text = text.trim();
    if text.is_empty() {
        return String::new();
    }
    format!("{TITLE_START}{text}{END}")
}

/// Removes the status. `hc` ignores a bare `clear`.
pub fn clear() -> String {
    format!("{START}state=clear{END}")
}

/// Encodes a status in at most [`MAX_FRAME_BYTES`]. The message gives way before the title.
pub fn status(update: &StateUpdate) -> String {
    let (state, app) = (update.state.as_str(), update.app.as_str());
    let mut head = format!("{START}state={state}:app={app}");
    if let Some(kind) = update.kind.filter(|_| update.state == AgentState::Blocked) {
        head.push_str(&format!(":kind={}", kind.as_str()));
    }
    if let Some(progress) = update.progress {
        head.push_str(&format!(":progress={}", progress.min(100)));
    }
    let mut room = MAX_FRAME_BYTES - head.len() - END.len();
    let title = field(":title=", &clean(&update.title, MAX_TITLE_BYTES), room);
    room -= title.len();
    let message = field(":msg=", &clean(&update.message, MAX_MESSAGE_BYTES), room);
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
    use crate::model::{BlockedKind, OscApp};

    fn update(app: OscApp, state: AgentState, title: &str, message: &str) -> StateUpdate {
        StateUpdate {
            app,
            state,
            kind: None,
            title: title.to_owned(),
            message: message.to_owned(),
            progress: None,
        }
    }

    fn decoded(frame: &str, name: &str) -> Option<String> {
        let body = frame.strip_prefix(START)?.strip_suffix(END)?;
        let value = body.split(':').find_map(|f| f.strip_prefix(name))?;
        String::from_utf8(STANDARD.decode(value).ok()?).ok()
    }

    #[test]
    fn frames_follow_the_wire_format() {
        assert_eq!(clear(), "\x1b]7501;state=clear\x1b\\");
        assert_eq!(
            status(&StateUpdate {
                progress: Some(0),
                ..update(OscApp::Claude, AgentState::Working, "T", "hi")
            }),
            "\x1b]7501;state=working:app=claude:progress=0:title=VA==:msg=aGk=\x1b\\"
        );
        let question = Some(BlockedKind::Question);
        assert_eq!(
            status(&StateUpdate {
                kind: question,
                ..update(OscApp::Codex, AgentState::Blocked, "", "")
            }),
            "\x1b]7501;state=blocked:app=codex:kind=question\x1b\\"
        );
        assert_eq!(
            status(&StateUpdate {
                kind: question,
                progress: Some(200),
                ..update(OscApp::Antigravity, AgentState::Done, "", "")
            }),
            "\x1b]7501;state=done:app=antigravity:progress=100\x1b\\"
        );
    }

    #[test]
    fn controls_are_inert_before_the_encoding_hides_them() {
        let attack = "x\x1b]52;c;QQ==\x07\u{9b}\u{7f}\u{202e}\x1b]7577;y\x1b\\";
        let frame = status(&update(
            OscApp::Foreman,
            AgentState::Working,
            attack,
            attack,
        ));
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
            let frame = status(&StateUpdate {
                kind: question,
                progress: Some(100),
                ..update(OscApp::Antigravity, AgentState::Blocked, &long, &long)
            });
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

    #[test]
    fn window_title_encodes_sanitizes_and_bounds_osc2() {
        assert_eq!(window_title(""), "");
        assert_eq!(window_title("   \t "), "");
        assert_eq!(
            window_title("foreman coordinator"),
            "\x1b]2;foreman coordinator\x1b\\"
        );
        let hostile = "x\x1b]52;c;QQ==\x07\u{9b}\u{7f}\u{202e}\x1b\\y";
        let frame = window_title(hostile);
        let body = frame
            .strip_prefix(TITLE_START)
            .and_then(|rest| rest.strip_suffix(END))
            .unwrap();
        assert!(!body.contains(char::is_control), "{body:?}");
        assert!(!body.contains('\u{202e}'), "{body:?}");
        assert!(body.starts_with("x␛]52;"), "{body:?}");
        for ch in ["a", "é", "🦀"] {
            let framed = window_title(&ch.repeat(100));
            let body = framed
                .strip_prefix(TITLE_START)
                .and_then(|rest| rest.strip_suffix(END))
                .unwrap();
            assert!(body.len() <= MAX_TITLE_BYTES && body.len() > MAX_TITLE_BYTES - 4);
        }
    }
}
