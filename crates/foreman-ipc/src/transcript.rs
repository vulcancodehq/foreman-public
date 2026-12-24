//! Scrubbed JSONL transcripts that a sidecar keeps in a private directory, one per job.

mod dir;
mod phases;
mod read;
mod retention;
mod writer;

pub use dir::{StoredTranscript, TranscriptDir, TranscriptFile, canonical_transcript_id};
pub use phases::PhaseSpans;
pub use read::TranscriptQuery;
#[cfg(feature = "async-server")]
pub use read::read_transcript;
pub use retention::{
    SweepLimits, TELEMETRY_TTL_MS, TRANSCRIPT_SWEEP, TranscriptUse, transcripts_to_remove,
};
#[cfg(feature = "async-server")]
pub use retention::{TranscriptIndex, spawn_periodic, sweep_transcripts};
pub use writer::{
    CapturedOutput, CapturedStream, OutputEnd, Transcript, TranscriptResult, TranscriptScope,
};
