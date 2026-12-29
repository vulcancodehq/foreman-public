use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use foreman_protocol::MAX_ARTIFACT_FRAME_BYTES;
use foreman_runtime::subprocess::{
    PgidKillGuard, child_has_exited, child_pgid, configure_setsid, drain_bounded_to_eof,
    terminate_process_group,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use super::usage::TabOpening;
use super::{BrowserError, BrowserError as BE};

const MAX_LINE: u64 = MAX_ARTIFACT_FRAME_BYTES as u64;
const MAX_STDERR: usize = 64 * 1024;

struct PendingCall {
    reply: oneshot::Sender<Result<Value, BrowserError>>,
    opening: Option<TabOpening>,
}

impl PendingCall {
    fn settle(self, result: Result<Value, BrowserError>) {
        drop(self.opening);
        let _ = self.reply.send(result);
    }
}

type PendingMap = HashMap<u64, PendingCall>;
type Pending = Arc<StdMutex<PendingMap>>;

fn lock_pending(p: &Pending) -> std::sync::MutexGuard<'_, PendingMap> {
    p.lock().unwrap_or_else(|e| e.into_inner())
}

struct PendingCleanupGuard {
    pending: Pending,
    id: u64,
    armed: bool,
}

impl PendingCleanupGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingCleanupGuard {
    fn drop(&mut self) {
        if self.armed {
            lock_pending(&self.pending).remove(&self.id);
        }
    }
}

struct ShimChild {
    child: Child,
    pgid: Option<i32>,
    group_guard: Option<PgidKillGuard>,
}

impl ShimChild {
    fn new(child: Child) -> Self {
        let pgid = child_pgid(&child);
        Self {
            child,
            pgid,
            group_guard: Some(PgidKillGuard::new(pgid)),
        }
    }

    async fn stop(&mut self, grace: Duration) {
        terminate_process_group(&mut self.child, self.pgid, grace).await;
        if let Some(guard) = self.group_guard.as_mut() {
            guard.disarm();
        }
    }
}

impl Drop for ShimChild {
    fn drop(&mut self) {
        drop(self.group_guard.take());
    }
}

#[derive(Clone)]
pub(super) struct ShimClient {
    writer_tx: mpsc::Sender<Vec<u8>>,
    next_id: Arc<AtomicU64>,
    pending: Pending,
    output_open: watch::Receiver<()>,
}

impl ShimClient {
    pub(super) async fn exited(mut self) {
        while self.output_open.changed().await.is_ok() {}
    }

    pub(super) fn same_process(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.pending, &other.pending)
    }
}

pub(super) struct ShimProc {
    pub(super) client: ShimClient,
    writer: JoinHandle<()>,
    reader: JoinHandle<()>,
    stderr: JoinHandle<String>,
    process: ShimChild,
}

impl ShimProc {
    pub(super) fn spawn(mut cmd: Command) -> Result<Self, BrowserError> {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        configure_setsid(&mut cmd);
        let mut process = ShimChild::new(cmd.spawn()?);
        let missing = || BE::Closed("missing shim pipe".into());
        let stdin = process.child.stdin.take().ok_or_else(missing)?;
        let stdout = process.child.stdout.take().ok_or_else(missing)?;
        let err_io = process.child.stderr.take().ok_or_else(missing)?;
        let pending = Arc::new(StdMutex::new(HashMap::new()));
        let (writer_tx, writer) = spawn_writer(stdin, Arc::clone(&pending));
        let (output_guard, output_open) = watch::channel(());
        let reader = spawn_router(stdout, Arc::clone(&pending), output_guard);
        let stderr = tokio::spawn(async move {
            let bytes = drain_bounded_to_eof(err_io, MAX_STDERR).await;
            String::from_utf8_lossy(&bytes).trim().to_owned()
        });
        Ok(Self {
            client: ShimClient {
                writer_tx,
                next_id: Arc::default(),
                pending,
                output_open,
            },
            process,
            reader,
            writer,
            stderr,
        })
    }

    pub(super) fn is_alive(&self) -> bool {
        matches!(child_has_exited(&self.process.child), Ok(false))
            && self.client.output_open.has_changed().is_ok()
            && !self.writer.is_finished()
    }

    pub(super) async fn stop(mut self, grace: Duration) -> JoinHandle<String> {
        drop(self.client);
        self.process.stop(grace).await;
        self.reader.abort();
        self.writer.abort();
        self.stderr
    }
}

fn spawn_writer(
    mut stdin: ChildStdin,
    pending: Pending,
) -> (mpsc::Sender<Vec<u8>>, JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(128);
    let handle = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if stdin.write_all(&frame).await.is_err() || stdin.flush().await.is_err() {
                for (_, call) in lock_pending(&pending).drain() {
                    call.settle(Err(BE::Closed("shim stdin write failed".into())));
                }
                break;
            }
        }
    });
    (tx, handle)
}

fn spawn_router(
    stdout: tokio::process::ChildStdout,
    pending: Pending,
    output_guard: watch::Sender<()>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let _output_guard = output_guard;
        let (mut reader, mut buf) = (BufReader::new(stdout), Vec::new());
        loop {
            buf.clear();
            let got = (&mut reader)
                .take(MAX_LINE)
                .read_until(b'\n', &mut buf)
                .await;
            let Ok(n) = got else { break };
            if n == 0 || !buf.ends_with(b"\n") {
                break;
            }
            let Ok(v) = serde_json::from_slice::<Value>(&buf) else {
                continue;
            };
            let Some(id) = v.get("id").and_then(Value::as_u64) else {
                continue;
            };
            if let Some(call) = lock_pending(&pending).remove(&id) {
                let r = if v.get("ok").and_then(Value::as_bool) == Some(true) {
                    Ok(v.get("value").cloned().unwrap_or(Value::Null))
                } else {
                    let c = v["error"]["code"].as_str().unwrap_or("shim_error").into();
                    let m = v["error"]["message"].as_str().unwrap_or("unknown").into();
                    Err(BE::ShimRpc(c, m))
                };
                call.settle(r);
            }
        }
        for (_, call) in lock_pending(&pending).drain() {
            call.settle(Err(BE::Closed("shim stdout closed".into())));
        }
    })
}

impl ShimClient {
    /// Holds `opening` until the shim answers or exits, even if the caller stops waiting.
    pub(super) async fn call(
        &self,
        op: &str,
        params: Value,
        to: Duration,
        opening: Option<TabOpening>,
    ) -> Result<Value, BrowserError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut raw = serde_json::to_vec(&json!({ "id": id, "op": op, "params": params }))
            .map_err(|e| BE::InvalidParam(e.to_string()))?;
        raw.push(b'\n');
        let Ok(permit) = self.writer_tx.reserve().await else {
            return Err(BE::Closed("shim writer closed".into()));
        };
        let (reply, rx) = oneshot::channel();
        let mut guard = PendingCleanupGuard {
            pending: Arc::clone(&self.pending),
            id,
            armed: opening.is_none(),
        };
        lock_pending(&self.pending).insert(id, PendingCall { reply, opening });
        permit.send(raw);
        match tokio::time::timeout(to, rx).await {
            Ok(Ok(res)) => {
                guard.disarm();
                res
            }
            Ok(Err(_)) => Err(BE::Closed("channel dropped".into())),
            Err(_) => Err(BE::Timeout(to)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::signal::unix::{SignalKind, signal};

    #[tokio::test]
    async fn liveness_probe_keeps_exited_leader_owned_for_descendant_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("shim.sh");
        std::fs::write(&script, "exec 3<&0\n/bin/cat <&3 >&2 &\nexit 0\n").unwrap();
        let mut exited = signal(SignalKind::child()).unwrap();
        let mut command = Command::new("/bin/sh");
        command.arg(script);
        let shim = ShimProc::spawn(command).unwrap();
        let writer = shim.client.clone();
        let id = shim.process.child.id().unwrap();
        while !child_has_exited(&shim.process.child).unwrap() {
            exited.recv().await.unwrap();
        }

        assert!(!shim.is_alive());
        assert_eq!(shim.process.child.id(), Some(id));
        let ShimProc {
            process, stderr, ..
        } = shim;
        drop(process);
        assert!(stderr.await.unwrap().is_empty());
        drop(writer);
    }
}
