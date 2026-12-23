use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::response::Response;
use foreman_store::Store;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant as TokioInstant, Sleep};
use tracing::warn;

use crate::error::{ForemandError, ForemandResult};

use super::{
    SyncContext, build_webhook_router_with_deliveries, interrupted_by_shutdown, processing_failed,
};

struct BoundedWebhookStream {
    inner: TcpStream,
    _permit: OwnedSemaphorePermit,
    read_timeout: Duration,
    write_timeout: Duration,
    read_sleep: Pin<Box<Sleep>>,
    write_sleep: Pin<Box<Sleep>>,
}

impl BoundedWebhookStream {
    fn new(
        inner: TcpStream,
        permit: OwnedSemaphorePermit,
        read_timeout: Duration,
        write_timeout: Duration,
    ) -> Self {
        let now = TokioInstant::now();
        Self {
            inner,
            _permit: permit,
            read_timeout,
            write_timeout,
            read_sleep: Box::pin(tokio::time::sleep_until(now + read_timeout)),
            write_sleep: Box::pin(tokio::time::sleep_until(now + write_timeout)),
        }
    }
}

impl AsyncRead for BoundedWebhookStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Ready(res) => {
                let deadline = TokioInstant::now() + self.read_timeout;
                self.read_sleep.as_mut().reset(deadline);
                Poll::Ready(res)
            }
            Poll::Pending => match self.read_sleep.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "webhook connection read timed out",
                ))),
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

impl AsyncWrite for BoundedWebhookStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match Pin::new(&mut self.inner).poll_write(cx, buf) {
            Poll::Ready(res) => {
                let deadline = TokioInstant::now() + self.write_timeout;
                self.write_sleep.as_mut().reset(deadline);
                Poll::Ready(res)
            }
            Poll::Pending => match self.write_sleep.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "webhook connection write timed out",
                ))),
                Poll::Pending => Poll::Pending,
            },
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct BoundedWebhookListener {
    listener: TcpListener,
    sem: Arc<Semaphore>,
    read_timeout: Duration,
    write_timeout: Duration,
    max_connections: usize,
}

impl axum::serve::Listener for BoundedWebhookListener {
    type Io = BoundedWebhookStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, addr) = match self.listener.accept().await {
                Ok(connection) => connection,
                Err(err) => {
                    handle_accept_error(err).await;
                    continue;
                }
            };
            let Ok(permit) = Arc::clone(&self.sem).try_acquire_owned() else {
                warn!(max = self.max_connections, %addr, "webhook connection cap reached; dropping");
                continue;
            };
            let _ = stream.set_nodelay(true);
            return (
                BoundedWebhookStream::new(stream, permit, self.read_timeout, self.write_timeout),
                addr,
            );
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

async fn handle_accept_error(err: io::Error) {
    warn!(error = %err, "transient accept error on webhook listener");
    if matches!(err.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    } else {
        tokio::task::yield_now().await;
    }
}

/// How a delivery that ran to its end leaves its idempotency row.
pub(super) enum DeliveryEnd {
    /// It owns no unsettled row.
    Settled(Response),
    /// It may have abandoned a row, which must be released so a redelivery is processed.
    Failed(Response),
}

pub(super) enum Admission {
    Started(JoinHandle<Response>),
    Full,
    Interrupted,
}

/// Webhook deliveries in progress. Each runs in its own task, so a sender that disconnects does not
/// cancel it.
pub(crate) struct WebhookDeliveries {
    slots: Arc<Semaphore>,
    limit: u32,
    interrupted: watch::Sender<bool>,
}

impl WebhookDeliveries {
    pub(super) fn new(limit: usize) -> Self {
        let limit = u32::try_from(limit.max(1)).unwrap_or(u32::MAX);
        Self {
            slots: Arc::new(Semaphore::new(limit as usize)),
            limit,
            interrupted: watch::Sender::new(false),
        }
    }

    /// Runs `work` in its own task, and `failed` if it does not settle. A refused `work` is never
    /// polled, and neither is its `failed` called.
    ///
    /// `work` must own its claim. The claim is then dropped as the task ends, however it ends, and
    /// never while the task can still succeed.
    pub(super) fn start(
        self: &Arc<Self>,
        store: Store,
        delivery_id: String,
        work: impl Future<Output = DeliveryEnd> + Send + 'static,
        failed: impl FnOnce() + Send + 'static,
    ) -> Admission {
        if *self.interrupted.borrow() {
            return Admission::Interrupted;
        }
        let Ok(slot) = Arc::clone(&self.slots).try_acquire_owned() else {
            return Admission::Full;
        };
        let deliveries = Arc::clone(self);
        Admission::Started(tokio::spawn(async move {
            let _slot = slot;
            let mut interrupted = deliveries.interrupted.subscribe();
            let mut task = tokio::spawn(work);
            let ended = tokio::select! {
                biased;
                ended = &mut task => Some(ended),
                _ = interrupted.wait_for(|interrupted| *interrupted) => None,
            };
            let ended = match ended {
                Some(ended) => ended,
                None => {
                    task.abort();
                    task.await
                }
            };
            let response = match ended {
                Ok(DeliveryEnd::Settled(response)) => return response,
                Ok(DeliveryEnd::Failed(response)) => response,
                Err(error) if error.is_panic() => {
                    warn!(delivery_id, %error, "webhook delivery panicked");
                    processing_failed()
                }
                Err(_) => {
                    warn!(delivery_id, "webhook delivery interrupted by shutdown");
                    interrupted_by_shutdown()
                }
            };
            failed();
            if let Err(error) = store.release_abandoned_webhook_deliveries().await {
                warn!(delivery_id, %error, "failed to release webhook delivery");
            }
            response
        }))
    }

    /// Stops every delivery in progress, releases its row and refuses new deliveries.
    pub(crate) fn interrupt(&self) {
        self.interrupted.send_replace(true);
    }

    /// Waits until no delivery is in progress and refuses new ones from then on. Dropping the
    /// future accepts deliveries again.
    pub(crate) async fn idle(&self) {
        if let Ok(slots) = self.slots.acquire_many(self.limit).await {
            slots.forget();
        }
    }
}

/// Bound loopback-only HTTP webhook server for Tailscale Funnel ingress.
pub struct WebhookServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    ctx: Arc<SyncContext>,
    deliveries: Arc<WebhookDeliveries>,
}

impl WebhookServer {
    pub async fn bind(ctx: Arc<SyncContext>) -> ForemandResult<Self> {
        ctx.core.config.webhook.validate()?;
        let listener = TcpListener::bind(ctx.core.config.webhook.bind_addr).await?;
        let local_addr = listener.local_addr()?;
        if !local_addr.ip().is_loopback() {
            return Err(ForemandError::NonLoopbackWebhookBind { addr: local_addr });
        }
        let deliveries = Arc::new(WebhookDeliveries::new(ctx.core.config.max_rpc_connections));
        Ok(Self {
            listener,
            local_addr,
            ctx,
            deliveries,
        })
    }

    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The deliveries this server starts. They outlive their connections, so whoever stops the
    /// server must also wait for them.
    pub(crate) fn deliveries(&self) -> Arc<WebhookDeliveries> {
        Arc::clone(&self.deliveries)
    }

    /// Serves incoming webhook deliveries with bounded concurrency and per-connection I/O
    /// timeouts. After `shutdown` it returns once every open connection has finished, so the
    /// caller sets the deadline.
    pub async fn serve(self, mut shutdown: watch::Receiver<bool>) -> io::Result<()> {
        let cfg = &self.ctx.core.config;
        let max_connections = cfg.max_rpc_connections.max(1);
        let bounded = BoundedWebhookListener {
            listener: self.listener,
            sem: Arc::new(Semaphore::new(max_connections)),
            read_timeout: cfg.rpc_read_timeout,
            write_timeout: cfg.rpc_write_timeout,
            max_connections,
        };
        axum::serve(
            bounded,
            build_webhook_router_with_deliveries(self.ctx, self.deliveries),
        )
        .with_graceful_shutdown(async move {
            let _ = shutdown.wait_for(|requested| *requested).await;
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use axum::http::StatusCode;
    use foreman_store::events::WebhookDeliveryClaim;
    use foreman_store::test_support::TempStore;
    use tokio::sync::{Notify, oneshot};

    use super::super::err_resp;
    use super::*;

    #[derive(Clone, Copy, Debug)]
    enum Ending {
        Settled,
        Failed,
        Panicked,
        Interrupted,
    }

    #[tokio::test]
    async fn a_delivery_keeps_its_row_only_when_it_was_processed() {
        for (ending, already_recorded, status, redelivery_is_new) in [
            (Ending::Settled, false, StatusCode::OK, false),
            (Ending::Failed, false, StatusCode::BAD_GATEWAY, true),
            (
                Ending::Panicked,
                false,
                StatusCode::INTERNAL_SERVER_ERROR,
                true,
            ),
            (
                Ending::Interrupted,
                false,
                StatusCode::SERVICE_UNAVAILABLE,
                true,
            ),
            (
                Ending::Interrupted,
                true,
                StatusCode::SERVICE_UNAVAILABLE,
                false,
            ),
        ] {
            let mut temp = TempStore::open().unwrap();
            let record = async |store: &Store| {
                store
                    .record_webhook_delivery("d1", Some("acme/app"), "push", 1_000)
                    .await
                    .unwrap()
            };
            if already_recorded {
                assert!(record(&temp).await);
            }
            let deliveries = Arc::new(WebhookDeliveries::new(1));
            let recorded = Arc::new(Notify::new());
            let work = {
                let store = temp.store().clone();
                let recorded = Arc::clone(&recorded);
                async move {
                    let claim = WebhookDeliveryClaim::new("d1");
                    let inserted = store
                        .claim_webhook_delivery(&claim, Some("acme/app"), "push", 1_000)
                        .await
                        .unwrap();
                    assert_eq!(inserted, !already_recorded);
                    recorded.notify_one();
                    match ending {
                        Ending::Settled => {
                            assert!(store.settle_webhook_delivery(&claim));
                            DeliveryEnd::Settled(err_resp(StatusCode::OK, ""))
                        }
                        Ending::Failed => {
                            DeliveryEnd::Failed(err_resp(StatusCode::BAD_GATEWAY, ""))
                        }
                        Ending::Panicked => panic!("delivery panics"),
                        Ending::Interrupted => pending().await,
                    }
                }
            };
            let (report, failed) = oneshot::channel();
            let failure = move || report.send(()).unwrap();
            let Admission::Started(response) =
                deliveries.start(temp.store().clone(), "d1".into(), work, failure)
            else {
                unreachable!("the only slot is free");
            };
            recorded.notified().await;
            if matches!(ending, Ending::Interrupted) {
                deliveries.interrupt();
            }
            deliveries.idle().await;
            temp.reopen().await.unwrap();
            assert_eq!(response.await.unwrap().status(), status, "{ending:?}");
            let settled = matches!(ending, Ending::Settled);
            assert_eq!(failed.await.is_err(), settled, "{ending:?}");
            assert_eq!(
                record(&temp).await,
                redelivery_is_new,
                "{ending:?}, already recorded: {already_recorded}"
            );
        }
    }
}
