//! Length-prefixed UTF-8 JSON framing constants, errors, and (with `async-io`) async byte stream I/O.

#[cfg(feature = "async-io")]
use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;
#[cfg(feature = "async-io")]
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Maximum control RPC frame size (16 MiB).
pub const MAX_CONTROL_FRAME_BYTES: usize = 16 * 1024 * 1024;

pub const DEFAULT_BROKER_MAX_FRAME_BYTES: usize = 256 * 1024;

/// Maximum artifact transfer frame size (64 MiB).
pub const MAX_ARTIFACT_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Upper bound on initial payload capacity and single incremental read chunk size.
#[cfg(feature = "async-io")]
const INITIAL_FRAME_CAPACITY: usize = 8 * 1024;
#[cfg(feature = "async-io")]
const READ_CHUNK_BYTES: usize = 8 * 1024;

/// Errors returned while reading or writing length-prefixed protocol frames.
#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("frame payload must not be empty")]
    EmptyFrame,

    #[error("frame payload size {len} exceeds maximum allowed {max} bytes")]
    FrameTooLarge { len: usize, max: usize },

    #[error("truncated frame: expected {expected} bytes, got {actual}")]
    TruncatedFrame { expected: usize, actual: usize },

    #[error("frame stream is poisoned after a framing error; close the connection")]
    StreamPoisoned,

    #[error("frame payload is not valid UTF-8: {0}")]
    InvalidUtf8(#[from] std::str::Utf8Error),

    #[error("frame JSON serialization or deserialization failed: {0}")]
    Json(#[from] serde_json::Error),

    #[error("frame I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[cfg(feature = "async-io")]
#[derive(Debug)]
enum ReadPhase {
    Header { buf: [u8; 4], filled: usize },
    Payload { expected_len: usize, buf: Vec<u8> },
    Poisoned,
}

/// Cancellation-safe stateful reader for 4-byte big-endian length-prefixed UTF-8 frames.
///
/// Callers must retain a single `FrameReader` per connection. Partial header and payload
/// bytes are stored across `.await` points so cancelling [`FrameReader::read_frame`] or
/// [`FrameReader::read_json_frame`] inside `tokio::select!` preserves already-read bytes
/// and resumes cleanly on the next call.
///
/// # Error poisoning
///
/// Any framing error that may leave unread or desynchronized bytes on the wire
/// ([`ProtocolError::FrameTooLarge`], [`ProtocolError::EmptyFrame`],
/// [`ProtocolError::TruncatedFrame`], or an I/O error) permanently poisons this reader.
/// Subsequent calls immediately return [`ProtocolError::StreamPoisoned`] without reading
/// from the underlying stream; callers must close the connection.
#[cfg(feature = "async-io")]
#[derive(Debug)]
pub struct FrameReader {
    phase: ReadPhase,
}

#[cfg(feature = "async-io")]
impl Default for FrameReader {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "async-io")]
impl FrameReader {
    /// Creates a new `FrameReader` positioned at a frame boundary.
    pub const fn new() -> Self {
        Self {
            phase: ReadPhase::Header {
                buf: [0u8; 4],
                filled: 0,
            },
        }
    }

    /// Reports whether an unfinished read has already consumed bytes of the next frame.
    pub const fn has_partial_frame(&self) -> bool {
        matches!(
            self.phase,
            ReadPhase::Header { filled: 1.., .. } | ReadPhase::Payload { .. }
        )
    }

    fn reset(&mut self) {
        self.phase = ReadPhase::Header {
            buf: [0u8; 4],
            filled: 0,
        };
    }

    fn poison(&mut self) {
        self.phase = ReadPhase::Poisoned;
    }

    /// Reads a single length-prefixed UTF-8 frame in a cancellation-safe manner.
    ///
    /// Returns `Ok(None)` on a clean EOF before any header byte is read.
    /// Returns `Err(ProtocolError::TruncatedFrame)` if EOF occurs mid-header or mid-payload.
    /// Returns `Err(ProtocolError::StreamPoisoned)` if a previous call failed with a
    /// stream-desynchronizing framing error.
    pub async fn read_frame<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, ProtocolError> {
        loop {
            match &mut self.phase {
                ReadPhase::Poisoned => return Err(ProtocolError::StreamPoisoned),
                ReadPhase::Header { buf, filled } => {
                    while *filled < buf.len() {
                        let n = match reader.read(&mut buf[*filled..]).await {
                            Ok(n) => n,
                            Err(err) => {
                                self.poison();
                                return Err(err.into());
                            }
                        };
                        if n == 0 {
                            if *filled == 0 {
                                return Ok(None);
                            }
                            let actual = *filled;
                            self.poison();
                            return Err(ProtocolError::TruncatedFrame {
                                expected: 4,
                                actual,
                            });
                        }
                        *filled += n;
                    }

                    let len = u32::from_be_bytes(*buf) as usize;
                    if len == 0 {
                        self.poison();
                        return Err(ProtocolError::EmptyFrame);
                    }
                    if len > max_bytes {
                        self.poison();
                        return Err(ProtocolError::FrameTooLarge {
                            len,
                            max: max_bytes,
                        });
                    }

                    self.phase = ReadPhase::Payload {
                        expected_len: len,
                        buf: Vec::with_capacity(len.min(INITIAL_FRAME_CAPACITY)),
                    };
                }
                ReadPhase::Payload { expected_len, buf } => {
                    if *expected_len > max_bytes {
                        let len = *expected_len;
                        self.poison();
                        return Err(ProtocolError::FrameTooLarge {
                            len,
                            max: max_bytes,
                        });
                    }

                    let mut chunk = [0u8; READ_CHUNK_BYTES];
                    while buf.len() < *expected_len {
                        let remaining = *expected_len - buf.len();
                        let to_read = remaining.min(READ_CHUNK_BYTES);
                        let n = match reader.read(&mut chunk[..to_read]).await {
                            Ok(n) => n,
                            Err(err) => {
                                self.poison();
                                return Err(err.into());
                            }
                        };
                        if n == 0 {
                            let expected = *expected_len;
                            let actual = buf.len();
                            self.poison();
                            return Err(ProtocolError::TruncatedFrame { expected, actual });
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }

                    let payload = std::mem::take(buf);
                    self.reset();
                    std::str::from_utf8(&payload)?;
                    return Ok(Some(payload));
                }
            }
        }
    }

    /// Reads a length-prefixed UTF-8 frame in a cancellation-safe manner and deserializes JSON.
    ///
    /// Returns `Ok(None)` on a clean EOF before the next frame header.
    pub async fn read_json_frame<T: DeserializeOwned, R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        max_bytes: usize,
    ) -> Result<Option<T>, ProtocolError> {
        let Some(payload) = self.read_frame(reader, max_bytes).await? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(&payload)?))
    }
}

/// Writes a single 4-byte big-endian length-prefixed UTF-8 frame in one combined buffer
/// write and flushes.
///
/// # Cancellation safety
///
/// This function is **not** cancellation-safe. Dropping the returned future once polled
/// may leave a partial frame on the underlying stream; callers must close the connection
/// if a write is cancelled.
#[cfg(feature = "async-io")]
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
    max_bytes: usize,
) -> Result<(), ProtocolError> {
    let len = payload.len();
    if len == 0 {
        return Err(ProtocolError::EmptyFrame);
    }
    if len > max_bytes {
        return Err(ProtocolError::FrameTooLarge {
            len,
            max: max_bytes,
        });
    }
    let len_u32 = u32::try_from(len).map_err(|_| ProtocolError::FrameTooLarge {
        len,
        max: max_bytes,
    })?;
    std::str::from_utf8(payload)?;

    let mut frame = Vec::with_capacity(4 + len);
    frame.extend_from_slice(&len_u32.to_be_bytes());
    frame.extend_from_slice(payload);
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

/// Serializes `value` as JSON and writes it as a length-prefixed UTF-8 frame.
///
/// # Cancellation safety
///
/// This function is **not** cancellation-safe. Dropping the returned future once polled
/// may leave a partial frame on the underlying stream; callers must close the connection
/// if a write is cancelled.
#[cfg(feature = "async-io")]
pub async fn write_json_frame<T: Serialize, W: AsyncWrite + Unpin>(
    writer: &mut W,
    value: &T,
    max_bytes: usize,
) -> Result<(), ProtocolError> {
    let payload = serde_json::to_vec(value)?;
    write_frame(writer, &payload, max_bytes).await
}

#[cfg(all(test, feature = "async-io"))]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use std::collections::VecDeque;
    use std::io::Cursor;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::ReadBuf;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct Sample {
        msg: String,
        n: u32,
    }

    /// Deterministic async reader that yields queued byte chunks and returns `Pending`
    /// when its queue is empty (unless closed, in which case it signals EOF).
    struct SteppedReader {
        chunks: VecDeque<Vec<u8>>,
        closed: bool,
    }

    impl SteppedReader {
        fn new() -> Self {
            Self {
                chunks: VecDeque::new(),
                closed: false,
            }
        }

        fn push(&mut self, bytes: &[u8]) {
            self.chunks.push_back(bytes.to_vec());
        }

        fn close(&mut self) {
            self.closed = true;
        }
    }

    impl AsyncRead for SteppedReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if let Some(mut front) = self.chunks.pop_front() {
                let take = front.len().min(buf.remaining());
                buf.put_slice(&front[..take]);
                if take < front.len() {
                    self.chunks.push_front(front.split_off(take));
                }
                Poll::Ready(Ok(()))
            } else if self.closed {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        }
    }

    #[tokio::test]
    async fn roundtrips_json_frame_and_returns_none_on_trailing_eof() {
        let input = Sample {
            msg: "hello".to_owned(),
            n: 42,
        };
        let mut buf = Vec::new();
        write_json_frame(&mut buf, &input, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap();

        let expected_len = u32::try_from(buf.len() - 4).unwrap();
        assert_eq!(&buf[..4], &expected_len.to_be_bytes());

        let mut cursor = Cursor::new(buf);
        let mut frame_reader = FrameReader::new();
        let decoded: Option<Sample> = frame_reader
            .read_json_frame(&mut cursor, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap();
        assert_eq!(decoded, Some(input));

        let eof: Option<Sample> = frame_reader
            .read_json_frame(&mut cursor, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap();
        assert_eq!(eof, None);
    }

    #[tokio::test]
    async fn frame_reader_is_cancellation_safe_mid_header_and_mid_payload() {
        let input = Sample {
            msg: "cancellation-safe".to_owned(),
            n: 7,
        };
        let mut wire = Vec::new();
        write_json_frame(&mut wire, &input, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap();

        let mut reader = SteppedReader::new();
        let mut frame_reader = FrameReader::new();
        assert!(!frame_reader.has_partial_frame());

        reader.push(&wire[..2]);
        tokio::select! {
            biased;
            res = frame_reader.read_json_frame::<Sample, _>(&mut reader, MAX_CONTROL_FRAME_BYTES) => {
                panic!("expected Pending after partial header, got {res:?}");
            }
            () = std::future::ready(()) => {}
        }

        assert!(frame_reader.has_partial_frame());

        reader.push(&wire[2..9]);
        tokio::select! {
            biased;
            res = frame_reader.read_json_frame::<Sample, _>(&mut reader, MAX_CONTROL_FRAME_BYTES) => {
                panic!("expected Pending after partial payload, got {res:?}");
            }
            () = std::future::ready(()) => {}
        }

        assert!(frame_reader.has_partial_frame());

        reader.push(&wire[9..]);
        reader.close();
        let decoded: Option<Sample> = frame_reader
            .read_json_frame(&mut reader, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap();
        assert_eq!(decoded, Some(input));
        assert!(!frame_reader.has_partial_frame());

        let eof: Option<Sample> = frame_reader
            .read_json_frame(&mut reader, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap();
        assert_eq!(eof, None);
    }

    #[tokio::test]
    async fn poisons_reader_after_oversized_frame_preventing_smuggling() {
        let hidden = Sample {
            msg: "smuggled".to_owned(),
            n: 99,
        };
        let mut smuggled_frame = Vec::new();
        write_json_frame(&mut smuggled_frame, &hidden, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap();

        let oversized_len = u32::try_from(smuggled_frame.len()).unwrap().max(32);
        let mut wire = oversized_len.to_be_bytes().to_vec();
        wire.extend_from_slice(&smuggled_frame);

        let mut cursor = Cursor::new(wire);
        let mut frame_reader = FrameReader::new();

        let err = frame_reader.read_frame(&mut cursor, 16).await.unwrap_err();
        assert!(matches!(
            err,
            ProtocolError::FrameTooLarge { len, max: 16 } if len == oversized_len as usize
        ));
        assert_eq!(cursor.position(), 4);

        let second = frame_reader
            .read_frame(&mut cursor, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap_err();
        assert!(matches!(second, ProtocolError::StreamPoisoned));
        assert_eq!(cursor.position(), 4);

        let third = frame_reader
            .read_json_frame::<Sample, _>(&mut cursor, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap_err();
        assert!(matches!(third, ProtocolError::StreamPoisoned));
        assert_eq!(cursor.position(), 4);
    }

    #[tokio::test]
    async fn frame_eof_and_error_cases_table() {
        let mut empty = Cursor::new(Vec::<u8>::new());
        assert_eq!(
            FrameReader::new()
                .read_frame(&mut empty, MAX_CONTROL_FRAME_BYTES)
                .await
                .unwrap(),
            None
        );

        let framed = |len: u32, payload: &[u8]| {
            let mut raw = len.to_be_bytes().to_vec();
            raw.extend_from_slice(payload);
            raw
        };
        let max_ctrl = u32::try_from(MAX_CONTROL_FRAME_BYTES).unwrap();

        type FrameCase = (&'static str, Vec<u8>, usize, fn(&ProtocolError) -> bool);
        let read_cases: Vec<FrameCase> = vec![
            (
                "partial_hdr_1",
                vec![0x00; 1],
                MAX_CONTROL_FRAME_BYTES,
                |e| {
                    matches!(
                        e,
                        ProtocolError::TruncatedFrame {
                            expected: 4,
                            actual: 1
                        }
                    )
                },
            ),
            (
                "partial_hdr_2",
                vec![0x00; 2],
                MAX_CONTROL_FRAME_BYTES,
                |e| {
                    matches!(
                        e,
                        ProtocolError::TruncatedFrame {
                            expected: 4,
                            actual: 2
                        }
                    )
                },
            ),
            (
                "partial_hdr_3",
                vec![0x00; 3],
                MAX_CONTROL_FRAME_BYTES,
                |e| {
                    matches!(
                        e,
                        ProtocolError::TruncatedFrame {
                            expected: 4,
                            actual: 3
                        }
                    )
                },
            ),
            ("zero_len", framed(0, b""), MAX_CONTROL_FRAME_BYTES, |e| {
                matches!(e, ProtocolError::EmptyFrame)
            }),
            ("oversized", framed(17, &[b'a'; 17]), 16, |e| {
                matches!(e, ProtocolError::FrameTooLarge { len: 17, max: 16 })
            }),
            (
                "invalid_utf8",
                framed(2, &[0xff, 0xfe]),
                MAX_CONTROL_FRAME_BYTES,
                |e| matches!(e, ProtocolError::InvalidUtf8(_)),
            ),
            (
                "truncated_body",
                framed(10, b"short"),
                MAX_CONTROL_FRAME_BYTES,
                |e| {
                    matches!(
                        e,
                        ProtocolError::TruncatedFrame {
                            expected: 10,
                            actual: 5
                        }
                    )
                },
            ),
            (
                "max_ctrl_immediate_eof",
                framed(max_ctrl, b""),
                MAX_CONTROL_FRAME_BYTES,
                |e| {
                    matches!(
                        e,
                        ProtocolError::TruncatedFrame {
                            expected: MAX_CONTROL_FRAME_BYTES,
                            actual: 0
                        }
                    )
                },
            ),
        ];
        for (name, bytes, max_bytes, check) in read_cases {
            let mut cursor = Cursor::new(bytes);
            let err = FrameReader::new()
                .read_frame(&mut cursor, max_bytes)
                .await
                .unwrap_err();
            assert!(check(&err), "read case {name}: unexpected {err:?}");
        }

        let mut out = Vec::new();
        assert!(matches!(
            write_frame(&mut out, b"", MAX_CONTROL_FRAME_BYTES).await,
            Err(ProtocolError::EmptyFrame)
        ));
        assert!(matches!(
            write_frame(&mut out, &[b'a'; 17], 16).await,
            Err(ProtocolError::FrameTooLarge { len: 17, max: 16 })
        ));
    }
}
