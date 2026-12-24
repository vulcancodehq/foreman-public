use foreman_protocol::models::HarnessKind;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRole {
    Implementer,
    Designer,
    Reviewer,
    Qa,
    Diagnostic,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDescriptor {
    pub role: SessionRole,
    pub repo: String,
    pub target_id: String,
    pub harness: Option<HarnessKind>,
    pub model: Option<String>,
    pub session_id: String,
    pub attachable: bool,
}

pub struct SessionHandle {
    pub session_id: String,
    pub role: SessionRole,
    pub descriptor: SessionDescriptor,
}

impl SessionHandle {
    pub fn new(descriptor: SessionDescriptor) -> Self {
        Self {
            session_id: descriptor.session_id.clone(),
            role: descriptor.role,
            descriptor,
        }
    }
}

#[cfg(feature = "async-runtime")]
mod execution {
    use std::io;

    use tokio::process::Command;
    use tokio::sync::watch;

    use super::{SessionDescriptor, SessionHandle};
    use crate::RuntimeResult;
    use crate::runtime::{BoxFuture, LaneRuntime, SpawnSpec, SpawnedLane};
    use crate::subprocess::{
        IsolatedSubprocessOptions, SubprocessOutcome, run_isolated_subprocess_with_spawn,
    };

    pub enum SessionRequest<'a> {
        Lane {
            runtime: &'a dyn LaneRuntime,
            spec: SpawnSpec,
        },
        Subprocess {
            command: Command,
            options: IsolatedSubprocessOptions,
            cancel: Option<&'a mut watch::Receiver<Option<String>>>,
            on_spawn: Option<Box<dyn FnOnce(u32) + Send + 'a>>,
        },
    }

    pub enum SessionProcess<'a> {
        Lane(SpawnedLane),
        /// Polling the future runs the subprocess and collects its bounded pipe output.
        Subprocess(BoxFuture<'a, io::Result<SubprocessOutcome>>),
    }

    pub type SessionExecution<'a> = (SessionHandle, SessionProcess<'a>);

    pub trait SessionTransport: Send + Sync {
        fn start<'a>(
            &'a self,
            descriptor: SessionDescriptor,
            request: SessionRequest<'a>,
        ) -> BoxFuture<'a, RuntimeResult<SessionExecution<'a>>>;
    }

    pub use SessionTransport as SessionExecutor;

    #[derive(Debug, Default, Clone, Copy)]
    pub struct DirectPipeTransport;

    impl SessionTransport for DirectPipeTransport {
        fn start<'a>(
            &'a self,
            descriptor: SessionDescriptor,
            request: SessionRequest<'a>,
        ) -> BoxFuture<'a, RuntimeResult<SessionExecution<'a>>> {
            Box::pin(async move {
                let process = match request {
                    SessionRequest::Lane { runtime, spec } => {
                        SessionProcess::Lane(runtime.spawn(spec).await?)
                    }
                    SessionRequest::Subprocess {
                        command,
                        options,
                        cancel,
                        on_spawn,
                    } => SessionProcess::Subprocess(Box::pin(run_isolated_subprocess_with_spawn(
                        command,
                        options,
                        cancel,
                        move |pid| {
                            if let Some(notify) = on_spawn {
                                notify(pid);
                            }
                        },
                    ))),
                };
                let handle = SessionHandle::new(SessionDescriptor {
                    attachable: false,
                    ..descriptor
                });
                Ok((handle, process))
            })
        }
    }
}

#[cfg(feature = "async-runtime")]
pub use execution::*;
