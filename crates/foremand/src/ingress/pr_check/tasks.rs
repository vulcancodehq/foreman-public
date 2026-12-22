use std::future::Future;
use std::sync::Mutex;

use tokio::sync::oneshot;
use tokio::task::{AbortHandle, JoinSet};

use crate::error::{ForemandError, ForemandResult};

pub(super) struct Tasks(Mutex<Option<JoinSet<()>>>);

impl Default for Tasks {
    fn default() -> Self {
        Self(Mutex::new(Some(JoinSet::new())))
    }
}

impl Tasks {
    pub(super) fn spawn(
        &self,
        task: impl Future<Output = ()> + Send + 'static,
    ) -> Option<AbortHandle> {
        self.start(|tasks| tasks.spawn(task))
    }

    pub(super) async fn blocking<T: Send + 'static>(
        &self,
        operation: impl FnOnce() -> ForemandResult<T> + Send + 'static,
    ) -> ForemandResult<T> {
        let (send, receive) = oneshot::channel();
        self.start(|tasks| {
            tasks.spawn_blocking(move || {
                let _ = send.send(operation());
            })
        })
        .ok_or_else(|| ForemandError::TaskJoin("PR check tasks are shutting down".into()))?;
        receive
            .await
            .map_err(|error| ForemandError::TaskJoin(error.to_string()))?
    }

    fn start(&self, spawn: impl FnOnce(&mut JoinSet<()>) -> AbortHandle) -> Option<AbortHandle> {
        let mut tasks = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let tasks = tasks.as_mut()?;
        while tasks.try_join_next().is_some() {}
        Some(spawn(tasks))
    }

    pub(super) fn abort_all(&self) {
        if let Some(tasks) = self
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_mut()
        {
            tasks.abort_all();
        }
    }

    pub(super) async fn shutdown(&self) {
        let tasks = self
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(mut tasks) = tasks {
            tasks.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    struct Aborted(Option<oneshot::Sender<()>>);

    impl Drop for Aborted {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    #[tokio::test]
    async fn shutdown_aborts_async_jobs_and_drains_an_active_file_operation() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let tasks = Arc::new(Tasks::default());
            let (started, async_started) = oneshot::channel();
            let (aborted, async_aborted) = oneshot::channel();
            tasks
                .spawn(async move {
                    let _guard = Aborted(Some(aborted));
                    started.send(()).unwrap();
                    pending::<()>().await;
                })
                .unwrap();
            let (started, file_started) = oneshot::channel();
            let (release, finish) = oneshot::channel();
            let file = tokio::spawn({
                let tasks = tasks.clone();
                async move {
                    tasks
                        .blocking(move || {
                            started.send(()).unwrap();
                            finish
                                .blocking_recv()
                                .map_err(|error| ForemandError::TaskJoin(error.to_string()))
                        })
                        .await
                }
            });
            async_started.await.unwrap();
            file_started.await.unwrap();
            let shutdown = tokio::spawn(async move { tasks.shutdown().await });
            async_aborted.await.unwrap();
            assert!(!shutdown.is_finished());
            release.send(()).unwrap();
            shutdown.await.unwrap();
            file.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }
}
