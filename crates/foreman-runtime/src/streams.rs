//! Streaming stdout/stderr pipe capture and bounded rolling tail diagnostics.
//!
//! Async pipe readers continuously drain both child pipes into an [`OutputTailBuffer`]
//! and publish chunks to a bounded `tokio::sync::mpsc` channel using a serialized
//! non-blocking `try_send`, ensuring strictly monotonic sequence numbers, accurate
//! truncation markers, and zero backpressure deadlocks.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{mpsc, watch};

use crate::error::RuntimeError;
use crate::lock_unpoisoned;

pub use foreman_protocol::OutputStream;

/// Default maximum bytes read per streaming chunk (8 KiB).
pub const DEFAULT_MAX_CHUNK_BYTES: usize = 8 * 1024;

/// Default bounded channel capacity for live chunk delivery.
pub const DEFAULT_OUTPUT_CHANNEL_CAPACITY: usize = 256;

/// Default maximum bytes retained per stream in [`OutputTailBuffer`] (64 KiB).
pub const DEFAULT_TAIL_MAX_BYTES: usize = 64 * 1024;

/// Bounds governing pipe chunking, channel backpressure, and rolling tail memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputLimits {
    pub max_chunk_bytes: usize,
    pub channel_capacity: usize,
    pub tail_max_bytes: usize,
}

impl Default for OutputLimits {
    fn default() -> Self {
        Self {
            max_chunk_bytes: DEFAULT_MAX_CHUNK_BYTES,
            channel_capacity: DEFAULT_OUTPUT_CHANNEL_CAPACITY,
            tail_max_bytes: DEFAULT_TAIL_MAX_BYTES,
        }
    }
}

impl OutputLimits {
    /// Validates that chunk size and channel capacity are strictly positive.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.max_chunk_bytes == 0 {
            return Err(RuntimeError::InvalidConfig {
                reason: "output_limits.max_chunk_bytes must be greater than 0".to_owned(),
            });
        }
        if self.channel_capacity == 0 {
            return Err(RuntimeError::InvalidConfig {
                reason: "output_limits.channel_capacity must be greater than 0".to_owned(),
            });
        }
        Ok(())
    }
}

/// Single chunk emitted by a live lane's stdout or stderr stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputChunk {
    pub stream: OutputStream,
    pub bytes: Vec<u8>,
    pub seq: u64,
    /// `true` when one or more prior chunks were dropped due to subscriber backpressure. The
    /// dropped chunks can belong to either stream.
    pub truncated: bool,
}

/// Counters summarizing total stream volume, tail truncation, and subscriber drops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OutputStats {
    pub stdout_total_bytes: u64,
    pub stderr_total_bytes: u64,
    pub stdout_tail_truncated: bool,
    pub stderr_tail_truncated: bool,
    pub dropped_chunks: u64,
    pub dropped_bytes: u64,
}

#[derive(Debug)]
struct TailState {
    max_bytes: usize,
    stdout: VecDeque<u8>,
    stderr: VecDeque<u8>,
    stats: OutputStats,
}

impl TailState {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            stdout: VecDeque::new(),
            stderr: VecDeque::new(),
            stats: OutputStats::default(),
        }
    }

    fn push(&mut self, stream: OutputStream, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let (buf, total, truncated) = match stream {
            OutputStream::Stdout => (
                &mut self.stdout,
                &mut self.stats.stdout_total_bytes,
                &mut self.stats.stdout_tail_truncated,
            ),
            OutputStream::Stderr => (
                &mut self.stderr,
                &mut self.stats.stderr_total_bytes,
                &mut self.stats.stderr_tail_truncated,
            ),
        };
        *total = total.saturating_add(data.len() as u64);

        if self.max_bytes == 0 {
            *truncated = true;
            return;
        }

        if data.len() >= self.max_bytes {
            buf.clear();
            let start = data.len() - self.max_bytes;
            if start > 0 || *total > self.max_bytes as u64 {
                *truncated = true;
            }
            buf.extend(&data[start..]);
            return;
        }

        let overflow = (buf.len() + data.len()).saturating_sub(self.max_bytes);
        if overflow > 0 {
            buf.drain(..overflow);
            *truncated = true;
        }
        buf.extend(data);
    }
}

/// Thread-safe bounded rolling tail buffer retaining the latest stdout and stderr bytes.
#[derive(Debug, Clone)]
pub struct OutputTailBuffer {
    inner: Arc<Mutex<TailState>>,
}

impl OutputTailBuffer {
    /// Creates an empty tail buffer retaining up to `tail_max_bytes` per stream.
    pub fn new(tail_max_bytes: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TailState::new(tail_max_bytes))),
        }
    }

    /// Appends `data` to the bounded ring buffer for `stream`.
    pub fn push(&self, stream: OutputStream, data: &[u8]) {
        lock_unpoisoned(&self.inner).push(stream, data);
    }

    /// Records a chunk dropped due to bounded subscriber channel backpressure.
    pub fn record_dropped(&self, byte_len: usize) {
        let mut state = lock_unpoisoned(&self.inner);
        state.stats.dropped_chunks = state.stats.dropped_chunks.saturating_add(1);
        state.stats.dropped_bytes = state.stats.dropped_bytes.saturating_add(byte_len as u64);
    }

    /// Returns a contiguous copy of the retained tail bytes for `stream`.
    pub fn snapshot(&self, stream: OutputStream) -> Vec<u8> {
        let state = lock_unpoisoned(&self.inner);
        let buf = match stream {
            OutputStream::Stdout => &state.stdout,
            OutputStream::Stderr => &state.stderr,
        };
        let (a, b) = buf.as_slices();
        let mut out = Vec::with_capacity(buf.len());
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        out
    }

    /// Returns the retained tail for `stream` decoded as lossy UTF-8.
    pub fn snapshot_utf8_lossy(&self, stream: OutputStream) -> String {
        String::from_utf8_lossy(&self.snapshot(stream)).into_owned()
    }

    /// Returns accumulated stream and backpressure statistics.
    pub fn stats(&self) -> OutputStats {
        lock_unpoisoned(&self.inner).stats
    }
}

/// Serialized publication state shared between stdout and stderr pipe pumps so sequence
/// assignment, truncation tracking, and non-blocking `try_send` enqueue order always match.
struct PublishState {
    tx: Option<mpsc::Sender<OutputChunk>>,
    next_seq: u64,
    dropped_since_last_send: bool,
}

impl PublishState {
    fn new(tx: mpsc::Sender<OutputChunk>) -> Self {
        Self {
            tx: Some(tx),
            next_seq: 0,
            dropped_since_last_send: false,
        }
    }

    fn publish(&mut self, stream: OutputStream, bytes: Vec<u8>, tail: &OutputTailBuffer) {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let truncated = self.dropped_since_last_send;
        let chunk = OutputChunk {
            stream,
            bytes,
            seq,
            truncated,
        };

        if let Some(ref tx) = self.tx {
            match tx.try_send(chunk) {
                Ok(()) => {
                    self.dropped_since_last_send = false;
                }
                Err(mpsc::error::TrySendError::Full(dropped)) => {
                    tail.record_dropped(dropped.bytes.len());
                    self.dropped_since_last_send = true;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.tx = None;
                }
            }
        }
    }

    fn close(&mut self) {
        self.tx = None;
    }
}

/// Output channels and drain handle returned when starting async pipe capture.
pub(crate) struct PipeCapture {
    pub output_rx: mpsc::Receiver<OutputChunk>,
    pub output_tail: OutputTailBuffer,
    pub output_drained: watch::Receiver<bool>,
}

/// Spawns concurrent async readers for `stdout` and `stderr`.
pub(crate) fn spawn_pipe_capture<R1, R2>(
    stdout: Option<R1>,
    stderr: Option<R2>,
    limits: OutputLimits,
) -> PipeCapture
where
    R1: AsyncRead + Unpin + Send + 'static,
    R2: AsyncRead + Unpin + Send + 'static,
{
    let (tx, output_rx) = mpsc::channel(limits.channel_capacity);
    let output_tail = OutputTailBuffer::new(limits.tail_max_bytes);
    let (drained_tx, output_drained) = watch::channel(false);

    let publisher = Arc::new(Mutex::new(PublishState::new(tx)));
    let max_chunk_bytes = limits.max_chunk_bytes;

    let stdout_handle = spawn_pump(
        stdout,
        OutputStream::Stdout,
        max_chunk_bytes,
        &publisher,
        &output_tail,
    );
    let stderr_handle = spawn_pump(
        stderr,
        OutputStream::Stderr,
        max_chunk_bytes,
        &publisher,
        &output_tail,
    );

    tokio::spawn(async move {
        if let Some(h) = stdout_handle {
            let _ = h.await;
        }
        if let Some(h) = stderr_handle {
            let _ = h.await;
        }
        lock_unpoisoned(&publisher).close();
        let _ = drained_tx.send(true);
    });

    PipeCapture {
        output_rx,
        output_tail,
        output_drained,
    }
}

fn spawn_pump<R>(
    reader: Option<R>,
    stream: OutputStream,
    max_chunk_bytes: usize,
    publisher: &Arc<Mutex<PublishState>>,
    tail: &OutputTailBuffer,
) -> Option<tokio::task::JoinHandle<()>>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let reader = reader?;
    let publisher = Arc::clone(publisher);
    let tail = tail.clone();
    Some(tokio::spawn(async move {
        pump_stream(reader, stream, max_chunk_bytes, publisher, tail).await;
    }))
}

async fn pump_stream<R>(
    mut reader: R,
    stream: OutputStream,
    max_chunk_bytes: usize,
    publisher: Arc<Mutex<PublishState>>,
    tail: OutputTailBuffer,
) where
    R: AsyncRead + Unpin,
{
    let mut buf = vec![0u8; max_chunk_bytes];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                let slice = &buf[..n];
                tail.push(stream, slice);
                lock_unpoisoned(&publisher).publish(stream, slice.to_vec(), &tail);
            }
            Err(err) => {
                tracing::debug!(?stream, %err, "lane output pipe read terminated with error");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_limits_validation_rejects_zero_chunk_or_capacity() {
        assert!(OutputLimits::default().validate().is_ok());
        assert!(
            OutputLimits {
                max_chunk_bytes: 64,
                channel_capacity: 1,
                tail_max_bytes: 0,
            }
            .validate()
            .is_ok()
        );
        for invalid in [
            OutputLimits {
                max_chunk_bytes: 0,
                channel_capacity: 4,
                tail_max_bytes: 64,
            },
            OutputLimits {
                max_chunk_bytes: 64,
                channel_capacity: 0,
                tail_max_bytes: 64,
            },
        ] {
            assert!(matches!(
                invalid.validate(),
                Err(RuntimeError::InvalidConfig { .. })
            ));
        }
    }

    #[test]
    fn tail_buffer_retains_latest_bytes_independently_per_stream() {
        let tail = OutputTailBuffer::new(8);
        tail.push(OutputStream::Stdout, b"abcd");
        tail.push(OutputStream::Stdout, b"efghij");
        tail.push(OutputStream::Stderr, b"0123456789ABCDEF");

        assert_eq!(tail.snapshot(OutputStream::Stdout), b"cdefghij");
        assert_eq!(tail.snapshot(OutputStream::Stderr), b"89ABCDEF");
        assert_eq!(tail.snapshot_utf8_lossy(OutputStream::Stdout), "cdefghij");

        let stats = tail.stats();
        assert_eq!(stats.stdout_total_bytes, 10);
        assert_eq!(stats.stderr_total_bytes, 16);
        assert!(stats.stdout_tail_truncated);
        assert!(stats.stderr_tail_truncated);

        let zero_tail = OutputTailBuffer::new(0);
        zero_tail.push(OutputStream::Stdout, b"hello");
        assert!(zero_tail.snapshot(OutputStream::Stdout).is_empty());
        assert!(zero_tail.stats().stdout_tail_truncated);
        assert_eq!(zero_tail.stats().stdout_total_bytes, 5);
    }

    #[tokio::test]
    async fn backpressure_drops_chunks_without_blocking_and_marks_truncation() {
        use tokio::io::AsyncWriteExt as _;

        let (mut writer, reader) = tokio::io::duplex(4096);
        let limits = OutputLimits {
            max_chunk_bytes: 4,
            channel_capacity: 1,
            tail_max_bytes: 16,
        };
        let mut capture = spawn_pipe_capture(Some(reader), None::<tokio::io::DuplexStream>, limits);

        for payload in [b"1111", b"2222", b"3333", b"4444", b"5555", b"6666"] {
            writer.write_all(payload).await.unwrap();
            tokio::task::yield_now().await;
        }
        drop(writer);
        let _ = capture.output_drained.wait_for(|done| *done).await;

        let mut received = Vec::new();
        while let Some(chunk) = capture.output_rx.recv().await {
            received.push(chunk);
        }

        let stats = capture.output_tail.stats();
        assert_eq!(stats.stdout_total_bytes, 24);
        assert_eq!(
            capture.output_tail.snapshot(OutputStream::Stdout),
            b"3333444455556666"
        );
        assert!(stats.dropped_chunks > 0);
        assert!(stats.dropped_bytes > 0);
        assert!(!received.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_stdout_stderr_chunks_preserve_strict_seq_order_and_truncation() {
        use tokio::io::AsyncWriteExt as _;

        // 1. No-drop high-concurrency ordering check across stdout and stderr
        let (mut out_w, out_r) = tokio::io::duplex(8192);
        let (mut err_w, err_r) = tokio::io::duplex(8192);
        let mut capture = spawn_pipe_capture(
            Some(out_r),
            Some(err_r),
            OutputLimits {
                max_chunk_bytes: 4,
                channel_capacity: 512,
                tail_max_bytes: 1024,
            },
        );

        let w1 = tokio::spawn(async move {
            for _ in 0..80 {
                out_w.write_all(b"AAAA").await.unwrap();
            }
        });
        let w2 = tokio::spawn(async move {
            for _ in 0..80 {
                err_w.write_all(b"BBBB").await.unwrap();
            }
        });

        let mut prev_seq: Option<u64> = None;
        let mut out_bytes = 0usize;
        let mut err_bytes = 0usize;
        while let Some(chunk) = capture.output_rx.recv().await {
            if let Some(prev) = prev_seq {
                assert!(
                    chunk.seq > prev,
                    "out-of-order chunk seq: prev={prev}, got={}",
                    chunk.seq
                );
            }
            assert!(!chunk.truncated);
            prev_seq = Some(chunk.seq);
            match chunk.stream {
                OutputStream::Stdout => out_bytes += chunk.bytes.len(),
                OutputStream::Stderr => err_bytes += chunk.bytes.len(),
            }
        }
        w1.await.unwrap();
        w2.await.unwrap();
        let _ = capture.output_drained.wait_for(|done| *done).await;
        assert_eq!(out_bytes, 320);
        assert_eq!(err_bytes, 320);

        // 2. Drop-then-recover truncation flag accuracy under concurrent producers
        let (mut out_w2, out_r2) = tokio::io::duplex(8192);
        let (mut err_w2, err_r2) = tokio::io::duplex(8192);
        let mut cap2 = spawn_pipe_capture(
            Some(out_r2),
            Some(err_r2),
            OutputLimits {
                max_chunk_bytes: 4,
                channel_capacity: 2,
                tail_max_bytes: 64,
            },
        );
        for _ in 0..20 {
            out_w2.write_all(b"XXXX").await.unwrap();
            err_w2.write_all(b"YYYY").await.unwrap();
        }
        // Wait until both pumps have processed every pre-drain byte (guaranteeing channel Full
        // and `dropped_since_last_send == true`) before draining and writing the recovery chunk.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while {
                let s = cap2.output_tail.stats();
                s.stdout_total_bytes < 80 || s.stderr_total_bytes < 80 || s.dropped_chunks == 0
            } {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("pumps did not drain pre-drain bytes");
        assert!(cap2.output_tail.stats().dropped_chunks > 0);

        let mut seen = Vec::new();
        for _ in 0..2 {
            seen.push(cap2.output_rx.recv().await.unwrap());
        }
        out_w2.write_all(b"ZZZZ").await.unwrap();
        drop(out_w2);
        drop(err_w2);
        while let Some(chunk) = cap2.output_rx.recv().await {
            seen.push(chunk);
        }
        let _ = cap2.output_drained.wait_for(|done| *done).await;

        assert!(cap2.output_tail.stats().dropped_chunks > 0);
        let mut prev_seq = None;
        for chunk in &seen {
            if let Some(prev) = prev_seq {
                assert!(chunk.seq > prev);
            }
            prev_seq = Some(chunk.seq);
        }
        assert!(
            seen.iter().any(|c| c.truncated),
            "expected a post-drop chunk to carry truncated=true"
        );
        // Every chunk with a sequence gap relative to the previous received chunk must have truncated=true.
        for pair in seen.windows(2) {
            if pair[1].seq > pair[0].seq + 1 {
                assert!(
                    pair[1].truncated,
                    "gap from seq {} to {} was not marked truncated",
                    pair[0].seq, pair[1].seq
                );
            }
        }
    }
}
