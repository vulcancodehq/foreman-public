//! Frames between the bridge and the follower of one pane.

use foreman_ipc::{IpcError, read_json_frame_sync, write_json_frame_sync};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::model::{AgentId, AgentState, AgentView, BlockedKind, LogLine, OscApp};

const HEADER_BYTES: usize = 4;
const MAX_FRAME_BYTES: usize = 64 * 1024;

/// The first and only message of a follower.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub id: AgentId,
    pub nonce: String,
    pub pid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateUpdate {
    #[serde(default)]
    pub app: OscApp,
    pub state: AgentState,
    pub kind: Option<BlockedKind>,
    pub title: String,
    pub message: String,
    pub progress: Option<u8>,
}

impl From<&AgentView> for StateUpdate {
    fn from(view: &AgentView) -> Self {
        Self {
            app: view.app,
            state: view.state,
            kind: view.kind,
            title: view.title.clone(),
            message: view.message.clone(),
            progress: view.progress,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Frame {
    StateUpdate(StateUpdate),
    LogLine(LogLine),
    Clear,
    Shutdown,
}

pub fn encode(value: &impl Serialize) -> Result<Vec<u8>, IpcError> {
    let mut bytes = Vec::new();
    write_json_frame_sync(&mut bytes, value, MAX_FRAME_BYTES)?;
    Ok(bytes)
}

/// Collects bytes from a socket until a frame is whole.
#[derive(Debug, Default)]
pub struct Decoder(Vec<u8>);

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    /// Takes the next whole frame.
    pub fn take<T: DeserializeOwned>(&mut self) -> Result<Option<T>, IpcError> {
        let Some(header) = self.0.first_chunk::<HEADER_BYTES>() else {
            return Ok(None);
        };
        let length = u32::from_be_bytes(*header) as usize;
        let end = HEADER_BYTES + length;
        if length <= MAX_FRAME_BYTES && self.0.len() < end {
            return Ok(None);
        }
        let mut frame = self.0.get(..end).unwrap_or(&self.0);
        let value = read_json_frame_sync(&mut frame, MAX_FRAME_BYTES)?;
        self.0.drain(..end);
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_survive_any_split_and_reject_a_length_above_the_cap() {
        let frames = [
            Frame::LogLine(LogLine::meta("\"\\".repeat(2048))),
            Frame::Clear,
            Frame::Shutdown,
        ];
        let bytes: Vec<u8> = frames.iter().flat_map(|f| encode(f).unwrap()).collect();
        for size in [1, 5, bytes.len()] {
            let (mut decoder, mut seen) = (Decoder::default(), Vec::new());
            for chunk in bytes.chunks(size) {
                decoder.push(chunk);
                while let Some(frame) = decoder.take::<Frame>().unwrap() {
                    seen.push(frame);
                }
            }
            assert_eq!(seen, frames);
        }
        let mut decoder = Decoder::default();
        decoder.push(&u32::MAX.to_be_bytes());
        assert!(decoder.take::<Frame>().is_err());
    }

    #[test]
    fn a_state_update_without_an_app_shows_foreman() {
        let update = StateUpdate {
            app: OscApp::Deepseek,
            state: AgentState::Working,
            kind: None,
            title: "t".to_owned(),
            message: "m".to_owned(),
            progress: None,
        };
        let mut frame = serde_json::to_value(Frame::StateUpdate(update.clone())).unwrap();
        assert_eq!(frame["app"], "deepseek");
        frame.as_object_mut().unwrap().remove("app");
        let older = StateUpdate {
            app: OscApp::Foreman,
            ..update
        };
        assert_eq!(
            serde_json::from_value::<Frame>(frame).unwrap(),
            Frame::StateUpdate(older)
        );
    }
}
