//! Scrubbed per-attempt JSONL logs of lane output.
//!
//! Each generation has its own writer thread behind a bounded queue, so a slow disk never delays the
//! lane, its thread ID scan or its login check. Generations of one attempt share the open file.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;

use foreman_protocol::observability::{
    CaptureStatus, MAX_LANE_LOG_BYTES, StartFailureStage, lane_log_file_name,
};
use foreman_protocol::redact::{
    FragmentReason, Omission, RecordSink, SecretScrubber, StreamingLineScrubber, SuppressedReason,
    WithheldOutput, WithheldReason,
};
use foreman_runtime::{OutputChunk, OutputStream};
use foreman_store::{CaptureResult, LaneTelemetry, LaneTransition, NewLaneGeneration};
use serde::Serialize;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, timeout_at};
use tracing::warn;
use uuid::Uuid;

use super::log_dir::LaneLogFile;
use super::{LaneLifecycle, LaneLogFiles, StoredLaneLog};

/// Space kept for metadata once output stops being written.
const META_RESERVE_BYTES: u64 = 8 * 1024;
const MAX_BODY_BYTES: u64 = MAX_LANE_LOG_BYTES - META_RESERVE_BYTES;
const QUEUE_CHUNKS: usize = 256;

/// Longest repository, model or effort in a record. Even fully escaped, they fit
/// `MAX_ENCODED_RECORD_BYTES` together.
const MAX_FACT_BYTES: usize = 1024;

fn clip(fact: &str) -> Cow<'_, str> {
    if fact.len() <= MAX_FACT_BYTES {
        return Cow::Borrowed(fact);
    }
    let end = fact.floor_char_boundary(MAX_FACT_BYTES);
    Cow::Owned(format!("{}…", &fact[..end]))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl LaneLifecycle {
    pub(super) fn now_ms(&self) -> i64 {
        self.core.clock.now_utc().timestamp_millis()
    }

    /// Marks in `transition` that the start it rolls back failed at `stage`.
    pub(super) fn after_failed_start(
        transition: LaneTransition,
        stage: StartFailureStage,
    ) -> LaneTransition {
        transition.with_telemetry(LaneTelemetry::StartFailed(stage))
    }
}

/// What a generation's log says about it, and the secret it was given.
pub(super) struct CaptureStart {
    pub(super) attempt_id: Uuid,
    pub(super) repo: String,
    pub(super) issue: u64,
    pub(super) generation: u32,
    pub(super) facts: NewLaneGeneration,
    /// Newest earlier generation whose output was removed.
    pub(super) pruned_through: Option<u32>,
    pub(super) secrets: Arc<SecretScrubber>,
}

/// Sizes to cut logs back to before their next use. They outlive the writers that left them.
type PendingCuts = Arc<Mutex<HashMap<Uuid, u64>>>;

pub(super) struct LaneLogs {
    files: Arc<dyn LaneLogFiles>,
    open: Mutex<HashMap<Uuid, Weak<Mutex<AttemptLog>>>>,
    pending_cuts: PendingCuts,
}

impl LaneLogs {
    pub(super) fn new(files: Arc<dyn LaneLogFiles>) -> Self {
        Self {
            files,
            open: Mutex::default(),
            pending_cuts: PendingCuts::default(),
        }
    }

    /// Lists the stored logs, and forgets the pending cuts of logs that are gone.
    pub(super) fn list(&self) -> impl FnOnce() -> io::Result<Vec<StoredLaneLog>> + Send + 'static {
        let (files, cuts) = (Arc::clone(&self.files), Arc::clone(&self.pending_cuts));
        move || {
            let before = lock(&cuts).clone();
            let logs = files.list()?;
            lock(&cuts).retain(|id, size| {
                before.get(id) != Some(size) || logs.iter().any(|log| log.attempt_id == *id)
            });
            Ok(logs)
        }
    }

    /// Removes a log that no generation can write to.
    pub(super) fn remove(
        &self,
        attempt_id: Uuid,
    ) -> impl FnOnce() -> io::Result<()> + Send + 'static {
        let (files, cuts) = (Arc::clone(&self.files), Arc::clone(&self.pending_cuts));
        move || {
            files.remove(&lane_log_file_name(attempt_id))?;
            lock(&cuts).remove(&attempt_id);
            Ok(())
        }
    }

    /// Whether a generation of the attempt can still write to its log.
    pub(super) fn is_open(&self, attempt_id: Uuid) -> bool {
        lock(&self.open)
            .get(&attempt_id)
            .is_some_and(|log| log.strong_count() > 0)
    }

    fn attempt_log(&self, attempt_id: Uuid) -> Arc<Mutex<AttemptLog>> {
        let mut open = lock(&self.open);
        open.retain(|_, log| log.strong_count() > 0);
        if let Some(log) = open.get(&attempt_id).and_then(Weak::upgrade) {
            return log;
        }
        let log = Arc::new(Mutex::new(AttemptLog {
            files: Arc::clone(&self.files),
            attempt_id,
            file: None,
            pending_cuts: Arc::clone(&self.pending_cuts),
        }));
        open.insert(attempt_id, Arc::downgrade(&log));
        log
    }

    pub(super) fn start(&self, start: CaptureStart, ts_ms: i64) -> GenerationCapture {
        let (tx, mut queue) = mpsc::channel(QUEUE_CHUNKS);
        let progress = Arc::new(Mutex::new(Progress::default()));
        let recorder = Recorder {
            log: self.attempt_log(start.attempt_id),
            attempt_id: start.attempt_id,
            generation: start.generation,
            seq: 0,
            ts_ms,
            dropped: 0,
            halted: None,
            progress: Arc::clone(&progress),
        };
        if let Err(error) = thread::Builder::new()
            .name("lane-log".to_owned())
            .spawn(move || recorder.run(start, &mut queue))
        {
            warn!(%error, "failed to start a lane log writer");
        }
        GenerationCapture {
            feed: Mutex::new(Feed {
                tx: Some(tx),
                lost: Loss::default(),
                offered_bytes: 0,
            }),
            progress,
        }
    }
}

/// The open log of one attempt, shared by its overlapping generations.
struct AttemptLog {
    files: Arc<dyn LaneLogFiles>,
    attempt_id: Uuid,
    /// `None` until first use and after an error, so that the next use reopens and repairs it.
    file: Option<Box<dyn LaneLogFile>>,
    pending_cuts: PendingCuts,
}

impl AttemptLog {
    fn file(&mut self) -> io::Result<&mut dyn LaneLogFile> {
        if self.file.is_none() {
            self.file = Some(self.files.open(&lane_log_file_name(self.attempt_id))?);
        }
        let Some(file) = &mut self.file else {
            return Err(io::ErrorKind::NotFound.into());
        };
        let cut = lock(&self.pending_cuts).get(&self.attempt_id).copied();
        if let Some(size) = cut {
            file.truncate(size)?;
            lock(&self.pending_cuts).remove(&self.attempt_id);
        }
        Ok(file.as_mut())
    }

    /// Appends `record` unless the file would grow beyond `limit`. Takes the record back when
    /// `commit` refuses it once it is written.
    fn append(
        &mut self,
        record: &[u8],
        limit: u64,
        commit: impl FnOnce() -> bool,
    ) -> io::Result<bool> {
        let file = self.file()?;
        let size = file.size();
        if size.saturating_add(record.len() as u64) > limit {
            return Ok(false);
        }
        if let Err(error) = file.append(record) {
            self.file = None;
            return Err(error);
        }
        if commit() {
            return Ok(true);
        }
        lock(&self.pending_cuts).insert(self.attempt_id, size);
        self.file().map(|_| false)
    }
}

/// Output lost between the previous delivered message and the next one.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Loss {
    /// Dropped by the pipe reader, from an unknown stream.
    pipe: bool,
    stdout_bytes: u64,
    stderr_bytes: u64,
}

enum Message {
    Output {
        lost: Loss,
        ts_ms: i64,
        stream: OutputStream,
        bytes: Vec<u8>,
    },
    End {
        lost: Loss,
        end: CaptureEnd,
        reply: oneshot::Sender<CaptureResult>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EndReason {
    /// The process exited and all its output arrived.
    Exited,
    /// The process exited, but something it started still holds its output open.
    LeftOpen,
    /// The process still runs, but this daemon stops reading its output.
    Interrupted,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct CaptureEnd {
    pub(super) ts_ms: i64,
    pub(super) reason: EndReason,
    /// Bytes that the pipe reader dropped over the whole generation.
    pub(super) pipe_dropped_bytes: u64,
}

/// What a generation's writer has done so far. A record counts only if it was committed here
/// before the generation's result was reported.
#[derive(Default)]
struct Progress {
    captured_bytes: u64,
    /// Inspected and left out on purpose, which is not a loss.
    omitted_bytes: u64,
    write_failed: bool,
    /// Set when the generation's result was reported without its writer, which must stop writing.
    abandoned: bool,
}

struct Feed {
    tx: Option<mpsc::Sender<Message>>,
    lost: Loss,
    offered_bytes: u64,
}

/// Feeds one generation's output to its writer without waiting for it.
pub(super) struct GenerationCapture {
    feed: Mutex<Feed>,
    progress: Arc<Mutex<Progress>>,
}

impl GenerationCapture {
    pub(super) fn offer(&self, chunk: OutputChunk, ts_ms: i64) {
        let mut feed = lock(&self.feed);
        let bytes = chunk.bytes.len() as u64;
        feed.offered_bytes = feed.offered_bytes.saturating_add(bytes);
        feed.lost.pipe |= chunk.truncated;
        let Some(tx) = &feed.tx else {
            return;
        };
        let message = Message::Output {
            lost: feed.lost,
            ts_ms,
            stream: chunk.stream,
            bytes: chunk.bytes,
        };
        match tx.try_send(message) {
            Ok(()) => feed.lost = Loss::default(),
            Err(TrySendError::Full(_)) => match chunk.stream {
                OutputStream::Stdout => feed.lost.stdout_bytes += bytes,
                OutputStream::Stderr => feed.lost.stderr_bytes += bytes,
            },
            Err(TrySendError::Closed(_)) => feed.tx = None,
        }
    }

    /// Ends the log. When its writer does not finish by `deadline`, it may not write any more.
    pub(super) async fn finish(&self, end: CaptureEnd, deadline: Instant) -> CaptureResult {
        let (tx, lost, offered) = {
            let mut feed = lock(&self.feed);
            (feed.tx.take(), feed.lost, feed.offered_bytes)
        };
        let (reply, result) = oneshot::channel();
        let ended = async {
            tx?.send(Message::End { lost, end, reply }).await.ok()?;
            result.await.ok()
        };
        let ended = timeout_at(deadline, ended).await;
        if let Ok(Some(result)) = ended {
            return result;
        }
        let mut progress = lock(&self.progress);
        progress.abandoned = true;
        let bytes_captured = progress.captured_bytes;
        let status = if ended.is_ok() || progress.write_failed {
            CaptureStatus::WriteFailed
        } else if end.reason == EndReason::Interrupted {
            CaptureStatus::Interrupted
        } else {
            CaptureStatus::Partial
        };
        CaptureResult {
            status,
            bytes_captured,
            bytes_dropped: offered
                .saturating_add(end.pipe_dropped_bytes)
                .saturating_sub(bytes_captured)
                .saturating_sub(progress.omitted_bytes),
        }
    }
}

#[derive(Serialize)]
struct Record<'a> {
    v: u32,
    ts_ms: i64,
    r#gen: u32,
    seq: u64,
    #[serde(flatten)]
    body: RecordBody<'a>,
}

#[derive(Serialize)]
#[serde(tag = "stream", rename_all = "snake_case")]
enum RecordBody<'a> {
    Stdout { text: &'a str },
    Stderr { text: &'a str },
    Meta(MetaEvent<'a>),
}

#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum MetaEvent<'a> {
    PriorGenerationsPruned {
        up_to_gen: u32,
    },
    GenerationStart {
        repo: &'a str,
        issue: u64,
        role: Option<&'static str>,
        harness: Option<&'static str>,
        model: Option<&'a str>,
        effort: Option<&'a str>,
        route: &'static str,
    },
    StreamDiscontinuity {
        reason: LossReason,
        dropped_bytes: Option<u64>,
    },
    RecordSuppressed {
        reason: SuppressedReason,
        source: OutputStream,
        dropped_bytes: u64,
    },
    FragmentDiscarded {
        reason: FragmentReason,
        source: OutputStream,
        dropped_bytes: u64,
    },
    TextWithheld {
        reason: WithheldReason,
        source: OutputStream,
        dropped_bytes: u64,
    },
    RecordOmitted {
        reason: SuppressedReason,
        source: OutputStream,
        omitted_bytes: u64,
    },
    CapReached {
        max_bytes: u64,
    },
    CaptureInterrupted {
        bytes_captured: u64,
        bytes_dropped: u64,
        bytes_omitted: u64,
    },
    GenerationEnd {
        capture_status: CaptureStatus,
        bytes_captured: u64,
        bytes_dropped: u64,
        bytes_omitted: u64,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum LossReason {
    PipeDrop,
    RecorderDrop,
}

/// Why a writer persists no more output of its generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Halt {
    CapReached,
    WriteFailed,
}

struct Recorder {
    log: Arc<Mutex<AttemptLog>>,
    attempt_id: Uuid,
    generation: u32,
    seq: u64,
    ts_ms: i64,
    dropped: u64,
    halted: Option<Halt>,
    progress: Arc<Mutex<Progress>>,
}

impl Recorder {
    /// Borrows `queue` so that the log is released before the queue closes, even in a panic.
    fn run(mut self, start: CaptureStart, queue: &mut mpsc::Receiver<Message>) {
        let mut lines = [OutputStream::Stdout, OutputStream::Stderr]
            .map(|stream| StreamingLineScrubber::new(Arc::clone(&start.secrets), stream));
        self.write_header(&start);
        while let Some(message) = queue.blocking_recv() {
            match message {
                Message::Output {
                    lost,
                    ts_ms,
                    stream,
                    bytes,
                } => {
                    self.ts_ms = ts_ms;
                    self.apply_loss(lost, &mut lines);
                    lines[usize::from(stream == OutputStream::Stderr)].push(&bytes, &mut self);
                }
                Message::End { lost, end, reply } => {
                    let _ = reply.send(self.finish(lost, end, lines));
                    return;
                }
            }
        }
    }

    fn write_header(&mut self, start: &CaptureStart) {
        let size = {
            let mut log = lock(&self.log);
            if self.is_abandoned() {
                return;
            }
            log.file().map(|file| file.size())
        };
        match size {
            Ok(0) => {
                if let Some(up_to_gen) = start.pruned_through {
                    self.write_meta(MetaEvent::PriorGenerationsPruned { up_to_gen });
                }
            }
            Ok(_) => {}
            Err(error) => return self.fail(&error),
        }
        let facts = &start.facts;
        self.write_meta(MetaEvent::GenerationStart {
            repo: &clip(&start.repo),
            issue: start.issue,
            role: facts.role.map(|role| role.as_str()),
            harness: facts.harness.map(|harness| harness.as_str()),
            model: facts.model.as_deref().map(clip).as_deref(),
            effort: facts.effort.as_deref().map(clip).as_deref(),
            route: facts.route.as_str(),
        });
    }

    fn apply_loss(&mut self, lost: Loss, lines: &mut [StreamingLineScrubber; 2]) {
        let recorder_bytes = [lost.stdout_bytes, lost.stderr_bytes];
        self.dropped += recorder_bytes.iter().sum::<u64>();
        if lost.pipe && lines.iter().any(|line| !line.is_withholding()) {
            self.write_meta(MetaEvent::StreamDiscontinuity {
                reason: LossReason::PipeDrop,
                dropped_bytes: None,
            });
        }
        for (line, bytes) in lines.iter_mut().zip(recorder_bytes) {
            if bytes > 0 && !line.is_withholding() {
                self.write_meta(MetaEvent::StreamDiscontinuity {
                    reason: LossReason::RecorderDrop,
                    dropped_bytes: Some(bytes),
                });
            }
            if lost.pipe || bytes > 0 {
                line.interrupt(self);
            }
        }
    }

    /// Consumes the recorder so that its log is released before the result is reported.
    fn finish(
        mut self,
        lost: Loss,
        end: CaptureEnd,
        mut lines: [StreamingLineScrubber; 2],
    ) -> CaptureResult {
        self.ts_ms = end.ts_ms;
        self.apply_loss(lost, &mut lines);
        self.dropped += end.pipe_dropped_bytes;
        let lossy = self.dropped > 0;
        for line in &mut lines {
            line.finish(lossy, &mut self);
        }
        let (bytes_captured, bytes_omitted) = {
            let progress = lock(&self.progress);
            (progress.captured_bytes, progress.omitted_bytes)
        };
        let bytes_dropped = self.dropped;
        if end.reason == EndReason::Interrupted {
            self.write_meta(MetaEvent::CaptureInterrupted {
                bytes_captured,
                bytes_dropped,
                bytes_omitted,
            });
        } else {
            self.write_meta(MetaEvent::GenerationEnd {
                capture_status: self.status(end),
                bytes_captured,
                bytes_dropped,
                bytes_omitted,
            });
        }
        CaptureResult {
            status: self.status(end),
            bytes_captured,
            bytes_dropped,
        }
    }

    fn status(&self, end: CaptureEnd) -> CaptureStatus {
        match self.halted {
            Some(Halt::WriteFailed) => CaptureStatus::WriteFailed,
            _ if end.reason == EndReason::Interrupted => CaptureStatus::Interrupted,
            Some(Halt::CapReached) => CaptureStatus::Truncated,
            None if self.dropped > 0 || end.reason == EndReason::LeftOpen => CaptureStatus::Partial,
            None => CaptureStatus::Complete,
        }
    }

    fn encode_body(&self, body: RecordBody<'_>) -> Vec<u8> {
        let record = Record {
            v: 1,
            ts_ms: self.ts_ms,
            r#gen: self.generation,
            seq: self.seq + 1,
            body,
        };
        let mut line = serde_json::to_vec(&record).unwrap_or_default();
        line.push(b'\n');
        line
    }

    fn is_abandoned(&self) -> bool {
        lock(&self.progress).abandoned
    }

    /// Returns whether the record, which stands for `captured` and `omitted` bytes of output, was
    /// written. A failed write ends the generation's log.
    fn write(&mut self, record: &[u8], limit: u64, captured: u64, omitted: u64) -> bool {
        if self.halted == Some(Halt::WriteFailed) {
            return false;
        }
        let written = {
            let mut log = lock(&self.log);
            if self.is_abandoned() {
                return false;
            }
            log.append(record, limit, || {
                let mut progress = lock(&self.progress);
                if !progress.abandoned {
                    progress.captured_bytes += captured;
                    progress.omitted_bytes += omitted;
                }
                !progress.abandoned
            })
        };
        match written {
            Ok(written) => {
                self.seq += u64::from(written);
                written
            }
            Err(error) => {
                self.fail(&error);
                false
            }
        }
    }

    fn write_meta(&mut self, event: MetaEvent<'_>) {
        let record = self.encode_body(RecordBody::Meta(event));
        if !self.write(&record, MAX_LANE_LOG_BYTES, 0, 0) {
            self.reach_cap();
        }
    }

    /// Ends the generation's output after a record that did not fit the log.
    fn reach_cap(&mut self) {
        if self.halted.is_some() || self.is_abandoned() {
            return;
        }
        self.halted = Some(Halt::CapReached);
        let record = self.encode_body(RecordBody::Meta(MetaEvent::CapReached {
            max_bytes: MAX_LANE_LOG_BYTES,
        }));
        self.write(&record, MAX_LANE_LOG_BYTES, 0, 0);
    }

    fn fail(&mut self, error: &io::Error) {
        self.halted = Some(Halt::WriteFailed);
        lock(&self.progress).write_failed = true;
        warn!(
            attempt_id = %self.attempt_id,
            generation = self.generation,
            %error,
            "lane log write failed; the rest of this generation's output is not logged"
        );
    }
}

impl RecordSink for Recorder {
    fn encode(&mut self, stream: OutputStream, text: &str) -> Vec<u8> {
        self.encode_body(match stream {
            OutputStream::Stdout => RecordBody::Stdout { text },
            OutputStream::Stderr => RecordBody::Stderr { text },
        })
    }

    fn append(&mut self, record: Vec<u8>, raw_bytes: u64) {
        self.append_compacted(record, raw_bytes, 0);
    }

    fn append_compacted(&mut self, record: Vec<u8>, raw_bytes: u64, omitted: u64) {
        let captured = raw_bytes - omitted;
        if self.halted.is_some() || !self.write(&record, MAX_BODY_BYTES, captured, omitted) {
            self.dropped += raw_bytes;
            self.reach_cap();
        }
    }

    fn withheld(&mut self, source: OutputStream, output: WithheldOutput, raw_bytes: u64) {
        self.dropped += raw_bytes;
        let dropped_bytes = raw_bytes;
        self.write_meta(match output {
            WithheldOutput::RecordSuppressed(reason) => MetaEvent::RecordSuppressed {
                reason,
                source,
                dropped_bytes,
            },
            WithheldOutput::FragmentDiscarded(reason) => MetaEvent::FragmentDiscarded {
                reason,
                source,
                dropped_bytes,
            },
            WithheldOutput::TextWithheld(reason) => MetaEvent::TextWithheld {
                reason,
                source,
                dropped_bytes,
            },
        });
    }

    fn omit(&mut self, source: OutputStream, omission: Omission, raw_bytes: u64) -> bool {
        match omission {
            Omission::ThinkingTokens => {
                let mut progress = lock(&self.progress);
                if !progress.abandoned {
                    progress.omitted_bytes += raw_bytes;
                }
            }
            Omission::OversizedRecord => {
                let record = self.encode_body(RecordBody::Meta(MetaEvent::RecordOmitted {
                    reason: SuppressedReason::OversizedRecord,
                    source,
                    omitted_bytes: raw_bytes,
                }));
                if !self.write(&record, MAX_LANE_LOG_BYTES, 0, raw_bytes) {
                    self.dropped += raw_bytes;
                    self.reach_cap();
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::future::ready;
    use std::pin::pin;
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use foreman_protocol::LaneAccount;
    use foreman_protocol::observability::{GenerationRole, GenerationRoute};
    use foreman_protocol::redact::MAX_ENCODED_RECORD_BYTES;
    use foreman_protocol::redact::sink_cases::sink_cases;
    use foreman_test_support::{HANG_GUARD, wait_until_async};
    use futures_util::FutureExt;
    use serde_json::Value;

    use super::*;

    const SECRET: &str = "v1.lane-capability-under-test";
    const TS_MS: i64 = 1_700_000_000_000;

    /// Holds everything that reaches it while it is shut.
    #[derive(Default)]
    struct Gate {
        shut: Mutex<bool>,
        opened: Condvar,
        reached: AtomicUsize,
    }

    /// Keeps a gate shut until it is dropped, so that a failed test strands no writer.
    #[must_use]
    struct Shut<'a>(&'a Gate);

    impl Drop for Shut<'_> {
        fn drop(&mut self) {
            *lock(&self.0.shut) = false;
            self.0.opened.notify_all();
        }
    }

    impl Gate {
        fn shut(&self) -> Shut<'_> {
            *lock(&self.shut) = true;
            Shut(self)
        }

        fn pass(&self) {
            self.reached.fetch_add(1, Ordering::SeqCst);
            drop(self.opened.wait_while(lock(&self.shut), |shut| *shut));
        }

        fn reached(&self) -> usize {
            self.reached.load(Ordering::SeqCst)
        }
    }

    /// One in-memory log whose writes and closes can be stalled, and whose writes can fail.
    #[derive(Default)]
    struct FakeLog {
        /// Bytes that the log already held before the test.
        base: u64,
        written: Mutex<Vec<u8>>,
        appends: Gate,
        closes: Gate,
        refuse: AtomicBool,
        /// The append that panics, counted from 1.
        panics_at: Option<usize>,
        cuts_to_refuse: AtomicUsize,
    }

    impl FakeLog {
        fn records(&self) -> Vec<Value> {
            let written = lock(&self.written);
            assert!(written.is_empty() || written.ends_with(b"\n"));
            written
                .split(|&b| b == b'\n')
                .filter(|line| !line.is_empty())
                .map(|line| serde_json::from_slice(line).unwrap())
                .collect()
        }

        fn events(&self) -> Vec<String> {
            let name = |r: Value| Some(r.get("event")?.as_str()?.to_owned());
            self.records().into_iter().filter_map(name).collect()
        }

        fn texts(&self, stream: &str) -> Vec<String> {
            self.records()
                .into_iter()
                .filter(|record| record["stream"] == stream)
                .map(|record| record["text"].as_str().unwrap().to_owned())
                .collect()
        }
    }

    struct FakeFiles(Arc<FakeLog>);

    impl LaneLogFiles for FakeFiles {
        fn open(&self, _: &str) -> io::Result<Box<dyn LaneLogFile>> {
            Ok(Box::new(FakeFile(Arc::clone(&self.0))))
        }

        fn list(&self) -> io::Result<Vec<StoredLaneLog>> {
            let size = lock(&self.0.written).len() as u64;
            let stored = StoredLaneLog {
                attempt_id: Uuid::nil(),
                size,
                modified_ms: TS_MS,
            };
            Ok((size > 0).then_some(stored).into_iter().collect())
        }

        fn remove(&self, _: &str) -> io::Result<()> {
            lock(&self.0.written).clear();
            Ok(())
        }
    }

    struct FakeFile(Arc<FakeLog>);

    impl LaneLogFile for FakeFile {
        fn size(&self) -> u64 {
            self.0.base + lock(&self.0.written).len() as u64
        }

        fn append(&mut self, record: &[u8]) -> io::Result<()> {
            self.0.appends.pass();
            assert_ne!(Some(self.0.appends.reached()), self.0.panics_at);
            if self.0.refuse.load(Ordering::SeqCst) {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            lock(&self.0.written).extend_from_slice(record);
            Ok(())
        }

        fn truncate(&mut self, size: u64) -> io::Result<()> {
            let left = |refusals: usize| refusals.checked_sub(1);
            let refusals = &self.0.cuts_to_refuse;
            if refusals
                .try_update(Ordering::SeqCst, Ordering::SeqCst, left)
                .is_ok()
            {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            lock(&self.0.written).truncate((size - self.0.base) as usize);
            Ok(())
        }
    }

    impl Drop for FakeFile {
        fn drop(&mut self) {
            self.0.closes.pass();
        }
    }

    fn logs(log: FakeLog) -> (Arc<FakeLog>, LaneLogs) {
        let log = Arc::new(log);
        (Arc::clone(&log), LaneLogs::new(Arc::new(FakeFiles(log))))
    }

    fn start(logs: &LaneLogs, generation: u32, pruned_through: Option<u32>) -> GenerationCapture {
        start_model(logs, generation, pruned_through, "opus")
    }

    fn start_model(
        logs: &LaneLogs,
        generation: u32,
        pruned_through: Option<u32>,
        model: &str,
    ) -> GenerationCapture {
        let start = CaptureStart {
            attempt_id: Uuid::nil(),
            repo: "acme/app".into(),
            issue: 7,
            generation,
            facts: NewLaneGeneration {
                role: Some(GenerationRole::Implementer),
                route: GenerationRoute::Primary,
                account: LaneAccount::Primary,
                harness: None,
                provider: None,
                model: Some(model.into()),
                effort: None,
                started_at_ms: TS_MS,
                provision_ms: None,
                spawn_ms: None,
                context_window_tokens: None,
                auto_compact_tokens: None,
            },
            pruned_through,
            secrets: Arc::new(SecretScrubber::new([SECRET])),
        };
        logs.start(start, TS_MS)
    }

    fn offer(capture: &GenerationCapture, stream: OutputStream, text: &str, truncated: bool) {
        let chunk = OutputChunk {
            stream,
            bytes: text.as_bytes().to_vec(),
            seq: 0,
            truncated,
        };
        capture.offer(chunk, TS_MS);
    }

    /// Gives up on the writer at once.
    async fn give_up(capture: &GenerationCapture, reason: EndReason) -> CaptureResult {
        let end = CaptureEnd {
            ts_ms: TS_MS,
            reason,
            pipe_dropped_bytes: 0,
        };
        capture.finish(end, Instant::now()).await
    }

    async fn end(capture: &GenerationCapture, pipe_dropped_bytes: u64) -> CaptureResult {
        let end = CaptureEnd {
            ts_ms: TS_MS,
            reason: EndReason::Exited,
            pipe_dropped_bytes,
        };
        capture.finish(end, Instant::now() + HANG_GUARD).await
    }

    async fn until(condition: impl Fn() -> bool) {
        let met = || ready(condition().then_some(()));
        wait_until_async(HANG_GUARD, met).await.unwrap();
    }

    use OutputStream::{Stderr, Stdout};

    #[tokio::test]
    async fn output_is_logged_scrubbed_and_accounted_for() {
        let (log, logs) = logs(FakeLog::default());
        let capture = start(&logs, 1, None);
        offer(&capture, Stdout, "cap v1.lane-capab", false);
        offer(&capture, Stderr, "warned\n", false);
        offer(&capture, Stdout, "ility-under-test ok\nunfinished", false);
        let result = end(&capture, 0).await;
        assert_eq!(
            result,
            CaptureResult {
                status: CaptureStatus::Partial,
                bytes_captured: 44,
                bytes_dropped: 10,
            }
        );
        assert_eq!(log.texts("stdout"), ["cap [REDACTED] ok"]);
        assert_eq!(log.texts("stderr"), ["warned"]);
        assert_eq!(
            log.events(),
            ["generation_start", "fragment_discarded", "generation_end"]
        );
        let records = log.records();
        let seqs: Vec<_> = records.iter().map(|r| r["seq"].as_u64().unwrap()).collect();
        assert_eq!(seqs, [1, 2, 3, 4, 5]);
        assert!(records.iter().all(|r| r["gen"] == 1 && r["v"] == 1));
        assert_eq!(records[0]["model"], "opus");
        assert_eq!(records[4]["capture_status"], "partial");
        assert!(!logs.is_open(Uuid::nil()));

        let capture = start(&logs, 2, None);
        let tick = r#"{"type":"system","subtype":"thinking_tokens"}"#;
        offer(&capture, Stdout, &format!("{tick}\ndone\n"), false);
        let result = end(&capture, 0).await;
        assert_eq!(
            (result.status, result.bytes_dropped),
            (CaptureStatus::Complete, 0)
        );
    }

    #[tokio::test]
    async fn missing_output_is_accounted_as_omitted_or_dropped() {
        for case in sink_cases(SECRET) {
            let name = case.name;
            let (log, logs) = logs(FakeLog::default());
            let capture = start(&logs, 1, None);
            let unfinished = [case.output.as_slice(), b"{\"n\":1}"].concat();
            for chunk in unfinished.chunks(8191) {
                let chunk = OutputChunk {
                    stream: Stdout,
                    bytes: chunk.to_vec(),
                    seq: 0,
                    truncated: false,
                };
                capture.offer(chunk, TS_MS);
            }
            let result = end(&capture, 0).await;
            assert_eq!(log.texts("stdout"), case.texts, "{name}");
            let mut events = log.events();
            assert_eq!(events.remove(0), "generation_start");
            assert_eq!(events.pop().unwrap(), "generation_end");
            let fragment = events.iter().position(|e| e == "fragment_discarded");
            events.remove(fragment.unwrap());
            assert_eq!(events, case.events, "{name}");
            assert_eq!(result.bytes_dropped, case.bytes_dropped + 7, "{name}");
            let records = log.records();
            let ended = records.last().unwrap();
            assert_eq!(ended["bytes_omitted"], case.bytes_omitted, "{name}");
            let marked = records.iter().filter(|r| r["event"] == "record_omitted");
            assert!(marked.clone().all(|r| r["reason"] == "oversized_record"
                && r["source"] == "stdout"
                && r["omitted_bytes"].as_u64() > Some(0)));
            let total = result.bytes_captured + result.bytes_dropped + case.bytes_omitted;
            assert_eq!(total, unfinished.len() as u64, "{name}");
            let written = lock(&log.written).clone();
            let longest = written.split_inclusive(|&b| b == b'\n').map(<[u8]>::len);
            assert!(longest.max().unwrap() <= MAX_ENCODED_RECORD_BYTES, "{name}");
        }
    }

    #[tokio::test]
    async fn a_generation_finishes_only_after_its_log_is_closed() {
        let complete = CaptureStatus::Complete;
        let failed = CaptureStatus::WriteFailed;
        for (output, panics_at, status) in [
            (None, None, complete),
            (Some("lost\n"), Some(2), failed),
            (None, Some(2), failed),
            (None, Some(1), failed),
        ] {
            let (log, logs) = logs(FakeLog {
                panics_at,
                ..FakeLog::default()
            });
            let closing = log.closes.shut();
            let capture = start(&logs, 1, None);
            if let Some(text) = output {
                offer(&capture, Stdout, text, false);
            }
            let mut finish = pin!(end(&capture, 0));
            let early = tokio::select! {
                biased;
                result = &mut finish => Some(result),
                () = until(|| log.closes.reached() > 0) => finish.as_mut().now_or_never(),
            };
            drop(closing);
            assert_eq!(early, None, "{output:?} {panics_at:?}");
            assert_eq!(finish.await.status, status);
            assert!(!logs.is_open(Uuid::nil()));
        }
    }

    #[tokio::test]
    async fn a_full_log_stays_within_its_hard_limit_through_repeated_resumes() {
        let (log, logs) = logs(FakeLog {
            base: MAX_BODY_BYTES - 500,
            ..FakeLog::default()
        });
        let mut statuses = Vec::new();
        for generation in 1..=60 {
            let capture = start(&logs, generation, Some(1));
            for _ in 0..4 {
                offer(
                    &capture,
                    Stdout,
                    "0123456789 0123456789 0123456789\n",
                    false,
                );
            }
            let result = end(&capture, 0).await;
            assert_eq!(result.bytes_captured + result.bytes_dropped, 4 * 33);
            statuses.push(result.status);
        }
        assert!(statuses.iter().all(|&s| s == CaptureStatus::Truncated));
        let written = lock(&log.written).len() as u64;
        assert!(log.base + written <= MAX_LANE_LOG_BYTES);
        assert!(log.base + written > MAX_LANE_LOG_BYTES - 512);
        assert!(log.events().contains(&"cap_reached".to_owned()));
        assert!(
            !log.events()
                .contains(&"prior_generations_pruned".to_owned())
        );
    }

    #[tokio::test]
    async fn a_failed_write_ends_only_the_log_of_its_generation() {
        let (log, logs) = logs(FakeLog::default());
        let capture = start(&logs, 1, None);
        offer(&capture, Stdout, "kept\n", false);
        until(|| !log.texts("stdout").is_empty()).await;
        log.refuse.store(true, Ordering::SeqCst);
        offer(&capture, Stdout, "lost\n", false);
        offer(&capture, Stdout, "lost\n", false);
        let result = end(&capture, 0).await;
        assert_eq!(
            result,
            CaptureResult {
                status: CaptureStatus::WriteFailed,
                bytes_captured: 5,
                bytes_dropped: 10,
            }
        );
        log.refuse.store(false, Ordering::SeqCst);
        let capture = start(&logs, 2, None);
        offer(&capture, Stdout, "again\n", false);
        assert_eq!(end(&capture, 0).await.status, CaptureStatus::Complete);
        assert_eq!(log.texts("stdout"), ["kept", "again"]);
    }

    #[tokio::test]
    async fn a_stalled_disk_never_blocks_the_feed_and_its_writer_stops_after_the_deadline() {
        let (log, logs) = logs(FakeLog::default());
        let stalled_disk = log.appends.shut();
        let stalled = start(&logs, 1, None);
        for _ in 0..QUEUE_CHUNKS * 2 {
            offer(&stalled, Stdout, "stale\n", false);
        }
        let gave_up = CaptureEnd {
            ts_ms: TS_MS,
            reason: EndReason::Exited,
            pipe_dropped_bytes: 3,
        };
        let result = stalled.finish(gave_up, Instant::now()).await;
        assert_eq!(
            result,
            CaptureResult {
                status: CaptureStatus::Partial,
                bytes_captured: 0,
                bytes_dropped: QUEUE_CHUNKS as u64 * 2 * 6 + 3,
            }
        );
        let next = start(&logs, 2, None);
        offer(&next, Stdout, "fresh\n", false);
        drop(stalled_disk);
        assert_eq!(end(&next, 0).await.status, CaptureStatus::Complete);
        assert_eq!(log.texts("stdout"), ["fresh"]);
    }

    #[tokio::test]
    async fn an_abandoned_writer_leaves_no_record_behind_its_reported_result() {
        for cuts_to_refuse in [0, 1] {
            let (log, logs) = logs(FakeLog {
                cuts_to_refuse: AtomicUsize::new(cuts_to_refuse),
                ..FakeLog::default()
            });
            let kept = start(&logs, 1, None);
            offer(&kept, Stdout, "kept\n", false);
            end(&kept, 0).await;
            let before = log.records();
            let stalled_disk = log.appends.shut();
            let begun = log.appends.reached();
            let in_flight = start(&logs, 2, None);
            offer(&in_flight, Stdout, "stale\n", false);
            until(|| log.appends.reached() > begun).await;
            let queued = start(&logs, 3, None);
            offer(&queued, Stdout, "stale\n", false);
            for capture in [&in_flight, &queued] {
                let result = give_up(capture, EndReason::Exited).await;
                assert_eq!(result.status, CaptureStatus::Partial);
                assert_eq!((result.bytes_captured, result.bytes_dropped), (0, 6));
            }
            let next = start(&logs, 4, None);
            drop(stalled_disk);
            assert_eq!(end(&next, 0).await.status, CaptureStatus::Complete);
            closed(&logs).await;
            let records = log.records();
            assert_eq!(records[..before.len()], before);
            let later: Vec<_> = records[before.len()..].iter().map(|r| &r["gen"]).collect();
            assert_eq!(later, [4, 4], "{cuts_to_refuse}");
        }
    }

    #[tokio::test]
    async fn an_abandoned_writer_omits_only_what_it_committed() {
        let long = "x".repeat(MAX_ENCODED_RECORD_BYTES);
        let tick = r#"{"type":"system","subtype":"thinking_tokens"}"#;
        for line in [long.clone(), format!(r#"{{"tool_result":"{long}"}}"#)] {
            let (log, logs) = logs(FakeLog::default());
            let capture = start(&logs, 1, None);
            until(|| log.events().len() == 1).await;
            let stalled_disk = log.appends.shut();
            offer(&capture, Stdout, &format!("{tick}\n{line}\n"), false);
            until(|| log.appends.reached() > 1).await;
            let result = give_up(&capture, EndReason::Exited).await;
            let dropped = line.len() as u64 + 1;
            assert_eq!((result.bytes_captured, result.bytes_dropped), (0, dropped));
            drop(stalled_disk);
            closed(&logs).await;
            let omitted = lock(&capture.progress).omitted_bytes;
            assert_eq!(omitted, tick.len() as u64 + 1);
        }
    }

    /// Leaves a record of the abandoned generation 1 that could not be cut off.
    async fn log_with_failed_cut(cuts_to_refuse: usize) -> (Arc<FakeLog>, LaneLogs) {
        let (log, logs) = logs(FakeLog {
            cuts_to_refuse: AtomicUsize::new(cuts_to_refuse),
            ..FakeLog::default()
        });
        let stalled_disk = log.appends.shut();
        let abandoned = start(&logs, 1, None);
        until(|| log.appends.reached() > 0).await;
        let result = give_up(&abandoned, EndReason::Exited).await;
        assert_eq!(result.status, CaptureStatus::Partial);
        drop(stalled_disk);
        closed(&logs).await;
        assert_eq!(generations(&log), [1]);
        (log, logs)
    }

    async fn closed(logs: &LaneLogs) {
        until(|| !logs.is_open(Uuid::nil())).await;
    }

    fn generations(log: &FakeLog) -> Vec<u64> {
        let records = log.records();
        records.iter().map(|r| r["gen"].as_u64().unwrap()).collect()
    }

    #[tokio::test]
    async fn a_failed_cut_is_repeated_by_a_generation_that_starts_after_the_writer_is_gone() {
        let (log, logs) = log_with_failed_cut(1).await;
        let next = end(&start(&logs, 2, None), 0).await;
        assert_eq!(next.status, CaptureStatus::Complete);
        assert_eq!(generations(&log), [2, 2]);
        assert!(lock(&logs.pending_cuts).is_empty());

        let (log, logs) = log_with_failed_cut(2).await;
        let refused = end(&start(&logs, 2, None), 0).await;
        assert_eq!(refused.status, CaptureStatus::WriteFailed);
        closed(&logs).await;
        let next = end(&start(&logs, 3, None), 0).await;
        assert_eq!(next.status, CaptureStatus::Complete);
        assert_eq!(generations(&log), [3, 3]);
        assert!(lock(&logs.pending_cuts).is_empty());
    }

    #[tokio::test]
    async fn a_failed_cut_is_forgotten_only_with_its_log() {
        let (_, logs) = log_with_failed_cut(1).await;
        assert_eq!(logs.list()().unwrap().len(), 1);
        assert_eq!(lock(&logs.pending_cuts).len(), 1);
        logs.remove(Uuid::nil())().unwrap();
        assert!(lock(&logs.pending_cuts).is_empty());

        let (log, logs) = log_with_failed_cut(1).await;
        lock(&log.written).clear();
        assert!(logs.list()().unwrap().is_empty());
        assert!(lock(&logs.pending_cuts).is_empty());
    }

    #[tokio::test]
    async fn a_shutdown_that_outruns_the_disk_is_an_interruption_unless_a_write_failed() {
        let (log, logs) = logs(FakeLog::default());
        let _stalled = log.appends.shut();
        let capture = start(&logs, 1, None);
        let result = give_up(&capture, EndReason::Interrupted).await;
        assert_eq!(result.status, CaptureStatus::Interrupted);

        for reason in [EndReason::Interrupted, EndReason::LeftOpen] {
            let capture = start(&logs, 2, None);
            lock(&capture.progress).write_failed = true;
            let result = give_up(&capture, reason).await;
            assert_eq!(result.status, CaptureStatus::WriteFailed);
        }
    }

    #[tokio::test]
    async fn a_full_log_truncates_even_a_generation_without_output() {
        for (free, events) in [
            (0, vec![]),
            (120, vec!["cap_reached"]),
            (320, vec!["generation_start", "cap_reached"]),
        ] {
            let (log, logs) = logs(FakeLog {
                base: MAX_LANE_LOG_BYTES - free,
                ..FakeLog::default()
            });
            let result = end(&start(&logs, 1, None), 0).await;
            assert_eq!(result.status, CaptureStatus::Truncated, "{free}");
            assert_eq!(log.events(), events, "{free}");
            assert!(lock(&log.written).len() as u64 <= free);
        }
    }

    #[tokio::test]
    async fn oversized_facts_do_not_grow_a_record_beyond_its_limit() {
        for model in ["m", "\u{1}", "é"].map(|text| text.repeat(65_536)) {
            let (log, logs) = logs(FakeLog::default());
            let capture = start_model(&logs, 1, None, &model);
            assert_eq!(end(&capture, 0).await.status, CaptureStatus::Complete);
            let written = lock(&log.written).clone();
            let longest = written.split_inclusive(|&b| b == b'\n').map(<[u8]>::len);
            assert!(longest.max().unwrap() <= MAX_ENCODED_RECORD_BYTES);
            let records = log.records();
            let shown = records[0]["model"].as_str().unwrap();
            assert!(model.starts_with(shown.strip_suffix('…').unwrap()));
            assert_eq!(records[0]["route"], "primary");
        }
    }

    #[tokio::test]
    async fn a_recorder_drop_hides_only_its_stream_and_a_pipe_drop_hides_both() {
        let (log, logs) = logs(FakeLog::default());
        let stalled_disk = log.appends.shut();
        let capture = start(&logs, 1, None);
        while lock(&capture.feed).lost == Loss::default() {
            offer(&capture, Stderr, "e\n", false);
        }
        drop(stalled_disk);
        let queue = lock(&capture.feed).tx.clone().unwrap();
        until(|| queue.capacity() == QUEUE_CHUNKS).await;
        drop(queue);
        offer(&capture, Stderr, "-----END KEY-----\nhidden\n", false);
        offer(&capture, Stdout, "shown\n", false);
        offer(&capture, Stderr, "x\n", true);
        offer(&capture, Stdout, "-----END KEY-----\nhidden\n", false);
        let result = end(&capture, 11).await;
        assert_eq!(result.status, CaptureStatus::Partial);
        assert_eq!(log.texts("stdout"), ["shown"]);
        assert!(log.texts("stderr").iter().all(|text| text == "e"));
        let losses: Vec<_> = log
            .records()
            .into_iter()
            .filter(|record| record["event"] == "stream_discontinuity")
            .map(|record| record["reason"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(losses, ["recorder_drop", "pipe_drop"]);
    }

    #[tokio::test]
    async fn a_new_file_names_the_generations_that_retention_removed() {
        for (base, expected) in [(0, "prior_generations_pruned"), (10, "generation_start")] {
            let (log, logs) = logs(FakeLog {
                base,
                ..FakeLog::default()
            });
            end(&start(&logs, 4, Some(3)), 0).await;
            assert_eq!(log.events()[0], expected);
        }
    }

    #[tokio::test]
    async fn overlapping_generations_share_one_log_in_whole_records() {
        let (log, logs) = logs(FakeLog::default());
        let (departing, live) = (start(&logs, 1, None), start(&logs, 2, None));
        for _ in 0..50 {
            offer(&departing, Stdout, "old\n", false);
            offer(&live, Stdout, "new\n", false);
        }
        assert!(logs.is_open(Uuid::nil()));
        for (capture, still_open) in [(&live, true), (&departing, false)] {
            assert_eq!(end(capture, 0).await.status, CaptureStatus::Complete);
            assert_eq!(logs.is_open(Uuid::nil()), still_open);
            assert_eq!(log.closes.reached() == 0, still_open);
        }
        for (generation, text) in [(1, "old"), (2, "new")] {
            let own: Vec<_> = log
                .records()
                .into_iter()
                .filter(|record| record["gen"] == generation)
                .collect();
            assert_eq!(own.len(), 52);
            assert!(own[1..51].iter().all(|record| record["text"] == text));
            assert!((1..).zip(&own).all(|(seq, record)| record["seq"] == seq));
        }
    }
}
