//! Zero-Tokio synchronous non-blocking Unix-domain socket JSON-RPC client driven by `poll(2)`.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::ops::ControlFlow;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use foreman_protocol::{
    MAX_CONTROL_FRAME_BYTES, PROTOCOL_VERSION, ProtocolError, RpcPayload, RpcRequest, RpcResponse,
};
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::socket::{UnixAddr, connect, getsockopt, sockopt};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use uuid::Uuid;

use crate::error::IpcError;
use crate::peer::{PeerCredentials, peer_credentials_std, verify_peer_uid_std};
use crate::privilege::{unix_stream_socket, validate_sun_path};

const INITIAL_READ_CAPACITY: usize = 8 * 1024;
const READ_CHUNK_BYTES: usize = 8 * 1024;

/// Configuration for [`SyncUnixRpcClient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncRpcConfig {
    pub read_timeout: Option<Duration>,
    pub write_timeout: Option<Duration>,
    pub max_frame_bytes: usize,
    pub expected_peer_uid: Option<u32>,
}

impl Default for SyncRpcConfig {
    fn default() -> Self {
        Self {
            read_timeout: Some(Duration::from_secs(30)),
            write_timeout: Some(Duration::from_secs(30)),
            max_frame_bytes: MAX_CONTROL_FRAME_BYTES,
            expected_peer_uid: None,
        }
    }
}

fn remaining(deadline: Option<Instant>, timeout: Duration) -> Result<Option<Duration>, IpcError> {
    let Some(deadline) = deadline else {
        return Ok(None);
    };
    let duration = deadline.saturating_duration_since(Instant::now());
    if duration.is_zero() {
        return Err(IpcError::Timeout(timeout));
    }
    Ok(Some(duration.max(Duration::from_millis(1))))
}

fn poll_until_ready(
    fd: BorrowedFd<'_>,
    events: PollFlags,
    deadline: Option<Instant>,
    timeout: Duration,
) -> Result<(), IpcError> {
    let mut fds = [PollFd::new(fd, events)];
    loop {
        let wait = remaining(deadline, timeout)?.map_or(PollTimeout::NONE, |d| {
            PollTimeout::try_from(d).unwrap_or(PollTimeout::MAX)
        });
        match poll(&mut fds, wait) {
            Ok(0) | Err(Errno::EINTR) => {}
            Ok(_)
                if fds[0]
                    .revents()
                    .is_some_and(|flags| flags.contains(PollFlags::POLLNVAL)) =>
            {
                return Err(io::Error::from(Errno::EBADF).into());
            }
            Ok(_) => return Ok(()),
            Err(err) => return Err(io::Error::from(err).into()),
        }
    }
}

fn connect_unix_nonblocking(
    socket_path: &Path,
    deadline: Option<Instant>,
    timeout: Duration,
) -> Result<UnixStream, IpcError> {
    validate_sun_path(socket_path)?;
    let conn_err = |err: Errno| IpcError::Connect {
        path: socket_path.to_path_buf(),
        source: err.into(),
    };
    let addr = UnixAddr::new(socket_path).map_err(conn_err)?;
    let fd = unix_stream_socket(true).map_err(conn_err)?;
    loop {
        match connect(fd.as_raw_fd(), &addr) {
            Ok(()) => break,
            Err(Errno::EINPROGRESS | Errno::EINTR) => {
                poll_until_ready(fd.as_fd(), PollFlags::POLLOUT, deadline, timeout)?;
                let error = getsockopt(&fd, sockopt::SocketError).map_err(conn_err)?;
                if error != 0 {
                    return Err(conn_err(Errno::from_raw(error)));
                }
                break;
            }
            Err(Errno::EAGAIN) => {
                // A full Linux AF_UNIX backlog returns EAGAIN without queuing a connect.
                const RETRY_MS: u16 = 5;
                let wait = remaining(deadline, timeout)?.map_or(RETRY_MS, |duration| {
                    duration.as_millis().min(u128::from(RETRY_MS)) as u16
                });
                match poll(&mut [], wait) {
                    Ok(_) | Err(Errno::EINTR) => {}
                    Err(err) => return Err(conn_err(err)),
                }
            }
            Err(err) => return Err(conn_err(err)),
        }
    }
    Ok(UnixStream::from(fd))
}

pub(crate) fn retry_eintr<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match f() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

struct DeadlineStream<'a> {
    stream: &'a mut UnixStream,
    deadline: Option<Instant>,
    timeout: Duration,
}

impl DeadlineStream<'_> {
    fn drive<T>(
        &mut self,
        events: PollFlags,
        mut op: impl FnMut(&mut UnixStream) -> io::Result<T>,
    ) -> io::Result<T> {
        loop {
            remaining(self.deadline, self.timeout)
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "RPC deadline exceeded"))?;
            match op(self.stream) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    poll_until_ready(self.stream.as_fd(), events, self.deadline, self.timeout)
                        .map_err(|err| match err {
                            IpcError::Timeout(_) => {
                                io::Error::new(io::ErrorKind::TimedOut, "RPC deadline exceeded")
                            }
                            IpcError::Io(io_err) => io_err,
                            other => io::Error::other(other.to_string()),
                        })?;
                }
                other => return other,
            }
        }
    }
}

impl Read for DeadlineStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.drive(PollFlags::POLLIN, |s| s.read(buf))
    }
}

impl Write for DeadlineStream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.drive(PollFlags::POLLOUT, |s| s.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.drive(PollFlags::POLLOUT, Write::flush)
    }
}

/// Writes a 4-byte big-endian length-prefixed UTF-8 frame synchronously.
pub fn write_frame_sync<W: Write>(
    writer: &mut W,
    payload: &[u8],
    max_bytes: usize,
) -> Result<(), IpcError> {
    let len = payload.len();
    if len == 0 {
        return Err(ProtocolError::EmptyFrame.into());
    }
    if len > max_bytes {
        return Err(ProtocolError::FrameTooLarge {
            len,
            max: max_bytes,
        }
        .into());
    }
    let len_u32 = u32::try_from(len).map_err(|_| ProtocolError::FrameTooLarge {
        len,
        max: max_bytes,
    })?;
    std::str::from_utf8(payload)?;

    let mut frame = Vec::with_capacity(4 + len);
    frame.extend_from_slice(&len_u32.to_be_bytes());
    frame.extend_from_slice(payload);
    writer.write_all(&frame)?;
    retry_eintr(|| writer.flush())?;
    Ok(())
}

/// Serializes `value` as JSON and writes it as a synchronous length-prefixed frame.
pub fn write_json_frame_sync<T: Serialize, W: Write>(
    writer: &mut W,
    value: &T,
    max_bytes: usize,
) -> Result<(), IpcError> {
    write_frame_sync(writer, &serde_json::to_vec(value)?, max_bytes)
}

/// Reads a single 4-byte big-endian length-prefixed UTF-8 frame synchronously (`Ok(None)` on clean EOF).
pub fn read_frame_sync<R: Read>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, IpcError> {
    let mut header = [0u8; 4];
    let mut filled = 0usize;
    while filled < 4 {
        match retry_eintr(|| reader.read(&mut header[filled..]))? {
            0 if filled == 0 => return Ok(None),
            0 => {
                return Err(ProtocolError::TruncatedFrame {
                    expected: 4,
                    actual: filled,
                }
                .into());
            }
            n => filled += n,
        }
    }
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 {
        return Err(ProtocolError::EmptyFrame.into());
    }
    if len > max_bytes {
        return Err(ProtocolError::FrameTooLarge {
            len,
            max: max_bytes,
        }
        .into());
    }
    let mut payload = Vec::with_capacity(len.min(INITIAL_READ_CAPACITY));
    let mut chunk = [0u8; READ_CHUNK_BYTES];
    while payload.len() < len {
        let to_read = (len - payload.len()).min(READ_CHUNK_BYTES);
        match retry_eintr(|| reader.read(&mut chunk[..to_read]))? {
            0 => {
                return Err(ProtocolError::TruncatedFrame {
                    expected: len,
                    actual: payload.len(),
                }
                .into());
            }
            n => payload.extend_from_slice(&chunk[..n]),
        }
    }
    std::str::from_utf8(&payload)?;
    Ok(Some(payload))
}

/// Reads a synchronous length-prefixed UTF-8 frame and deserializes JSON.
pub fn read_json_frame_sync<T: DeserializeOwned, R: Read>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<T>, IpcError> {
    read_frame_sync(reader, max_bytes)?
        .map(|b| Ok(serde_json::from_slice(&b)?))
        .transpose()
}

/// Synchronous Unix-domain socket RPC client with non-blocking `poll(2)` deadlines and poisoning.
pub struct SyncUnixRpcClient {
    stream: UnixStream,
    config: SyncRpcConfig,
    poisoned: bool,
}

impl SyncUnixRpcClient {
    /// Connects to `socket_path` under `write_timeout.or(read_timeout)` and optionally verifies peer UID.
    pub fn connect(socket_path: &Path, config: SyncRpcConfig) -> Result<Self, IpcError> {
        let connect_timeout = config.write_timeout.or(config.read_timeout);
        let deadline = connect_timeout.and_then(|d| Instant::now().checked_add(d));
        let stream = connect_unix_nonblocking(
            socket_path,
            deadline,
            connect_timeout.unwrap_or(Duration::ZERO),
        )?;
        if let Some(expected_uid) = config.expected_peer_uid {
            verify_peer_uid_std(&stream, expected_uid)?;
        }
        Ok(Self {
            stream,
            config,
            poisoned: false,
        })
    }

    /// Returns the kernel peer credentials of the connected Unix domain socket.
    pub fn peer_credentials(&self) -> Result<PeerCredentials, IpcError> {
        peer_credentials_std(&self.stream)
    }

    fn map_timeout(err: IpcError, timeout: Duration) -> IpcError {
        match err {
            IpcError::Io(ref e) if e.kind() == io::ErrorKind::TimedOut => {
                IpcError::Timeout(timeout)
            }
            IpcError::Protocol(ProtocolError::Io(ref e)) if e.kind() == io::ErrorKind::TimedOut => {
                IpcError::Timeout(timeout)
            }
            other => other,
        }
    }

    fn send_request(&mut self, op: &str, params: Value) -> Result<Uuid, IpcError> {
        if self.poisoned {
            return Err(IpcError::Poisoned);
        }
        let req = RpcRequest::new(op, params);
        let req_id = req.id;
        let timeout = self.config.write_timeout.unwrap_or(Duration::ZERO);
        let mut writer = DeadlineStream {
            stream: &mut self.stream,
            deadline: self
                .config
                .write_timeout
                .and_then(|d| Instant::now().checked_add(d)),
            timeout,
        };
        if let Err(err) = write_json_frame_sync(&mut writer, &req, self.config.max_frame_bytes) {
            self.poisoned = true;
            return Err(Self::map_timeout(err, timeout));
        }
        Ok(req_id)
    }

    fn read_validated_response(
        &mut self,
        expected_id: Uuid,
        deadline: Option<Instant>,
        timeout: Duration,
    ) -> Result<RpcResponse, IpcError> {
        let mut reader = DeadlineStream {
            stream: &mut self.stream,
            deadline,
            timeout,
        };
        let resp: RpcResponse = match read_json_frame_sync(&mut reader, self.config.max_frame_bytes)
        {
            Ok(Some(r)) => r,
            Ok(None) => {
                self.poisoned = true;
                return Err(IpcError::UnexpectedEof);
            }
            Err(err) => {
                self.poisoned = true;
                return Err(Self::map_timeout(err, timeout));
            }
        };
        if resp.v != PROTOCOL_VERSION {
            self.poisoned = true;
            return Err(IpcError::UnsupportedVersion {
                got: resp.v,
                expected: PROTOCOL_VERSION,
            });
        }
        if resp.id != expected_id {
            self.poisoned = true;
            return Err(IpcError::MismatchedId {
                expected: expected_id,
                actual: resp.id,
            });
        }
        Ok(resp)
    }

    /// Sends a unary RPC request and extracts the JSON result payload.
    pub fn call(&mut self, op: &str, params: Value) -> Result<Value, IpcError> {
        let req_id = self.send_request(op, params)?;
        let timeout = self.config.read_timeout.unwrap_or(Duration::ZERO);
        let deadline = self
            .config
            .read_timeout
            .and_then(|d| Instant::now().checked_add(d));
        match self
            .read_validated_response(req_id, deadline, timeout)?
            .payload
        {
            RpcPayload::Ok { result } => Ok(result),
            RpcPayload::StreamChunk { .. } | RpcPayload::StreamDone { .. } => {
                self.poisoned = true;
                Err(IpcError::UnexpectedStream)
            }
            RpcPayload::Err { error } => Err(IpcError::from_rpc_error(error)),
        }
    }

    /// Sends a streaming RPC request, invoking `on_chunk` for each `StreamChunk` until `StreamDone` or `Break`.
    pub fn subscribe<F>(&mut self, op: &str, params: Value, on_chunk: F) -> Result<(), IpcError>
    where
        F: FnMut(Value) -> ControlFlow<()>,
    {
        let deadline = self
            .config
            .read_timeout
            .and_then(|d| Instant::now().checked_add(d));
        self.subscribe_until(op, params, deadline, on_chunk)
            .map(|_| ())
    }

    /// Streaming variant with an explicit optional `read_deadline` (`None` streams indefinitely),
    /// returning `ControlFlow::Continue(done_payload)` on `StreamDone` or `ControlFlow::Break(b)` on early stop.
    pub fn subscribe_until<B, F>(
        &mut self,
        op: &str,
        params: Value,
        read_deadline: Option<Instant>,
        mut on_chunk: F,
    ) -> Result<ControlFlow<B, Value>, IpcError>
    where
        F: FnMut(Value) -> ControlFlow<B>,
    {
        let start = Instant::now();
        let effective_timeout = read_deadline
            .map(|dl| dl.saturating_duration_since(start))
            .unwrap_or(Duration::ZERO);
        let req_id = self.send_request(op, params)?;
        loop {
            match self
                .read_validated_response(req_id, read_deadline, effective_timeout)?
                .payload
            {
                RpcPayload::StreamChunk { result } => match on_chunk(result) {
                    ControlFlow::Continue(()) => {}
                    ControlFlow::Break(val) => {
                        let _ = self.stream.shutdown(Shutdown::Both);
                        self.poisoned = true;
                        return Ok(ControlFlow::Break(val));
                    }
                },
                RpcPayload::StreamDone { result } => return Ok(ControlFlow::Continue(result)),
                RpcPayload::Ok { .. } => {
                    self.poisoned = true;
                    return Err(IpcError::UnexpectedNonStream);
                }
                RpcPayload::Err { error } => return Err(IpcError::from_rpc_error(error)),
            }
        }
    }
}
