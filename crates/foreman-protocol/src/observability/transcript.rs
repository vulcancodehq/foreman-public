//! Reads of the scrubbed JSONL transcripts that a sidecar keeps of its backends' output.

use serde::{Deserialize, Serialize};

use super::CaptureStatus;
use crate::wire_enum;

wire_enum!(
    /// Where a page starts: at the first record, before the end, or at a cursor.
    "snake_case",
    pub enum TranscriptMode {
        Head,
        Tail,
        After,
    }
);

wire_enum!(
    /// Whether a page continues.
    ///
    /// `ok` pages continue at `next_cursor`. After `eof`, `next_cursor` returns only records that
    /// are written later. After `stale_cursor`, the caller must start again.
    "snake_case",
    pub enum TranscriptStatus {
        Ok,
        Eof,
        StaleCursor,
        Pruned,
        Unavailable,
    }
);

/// The part of a transcript that a caller asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptRange {
    pub mode: TranscriptMode,
    pub cursor: Option<String>,
    pub max_lines: Option<u32>,
    pub max_bytes: Option<usize>,
    pub max_response_bytes: Option<usize>,
}

macro_rules! transcript_params {
    ($(#[$meta:meta])* $name:ident, $id:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, ::serde::Serialize, ::serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct $name {
            pub $id: String,
            pub mode: $crate::observability::TranscriptMode,
            /// `next_cursor` of the previous page. Only `after` takes one, and requires it.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub cursor: Option<String>,
            /// 200 unless set, and at most 2,000.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub max_lines: Option<u32>,
            /// Upper bound for the records alone, before they are embedded in the response.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub max_bytes: Option<usize>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub max_response_bytes: Option<usize>,
        }

        impl $name {
            pub fn into_parts(self) -> (String, $crate::observability::TranscriptRange) {
                let range = $crate::observability::TranscriptRange {
                    mode: self.mode,
                    cursor: self.cursor,
                    max_lines: self.max_lines,
                    max_bytes: self.max_bytes,
                    max_response_bytes: self.max_response_bytes,
                };
                (self.$id, range)
            }
        }
    };
}
pub(super) use transcript_params;

/// One page of `reviewer.transcript` or `qa.transcript`, oldest record first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptPage {
    pub status: TranscriptStatus,
    /// Whether the transcript holds all the output, whatever part of it this page returns.
    pub capture_status: CaptureStatus,
    /// Persisted JSONL records without their final newline.
    pub lines: Vec<String>,
    pub has_more: bool,
    pub next_cursor: Option<String>,
}
