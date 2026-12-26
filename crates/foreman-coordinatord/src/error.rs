use foreman_github::GitHubError;
use foreman_ipc::IpcError;
use foreman_protocol::{
    ERR_FORBIDDEN, ERR_INTERNAL, ERR_INVALID_PARAMS, ERR_NOT_FOUND, ERR_OUTSIDE_GOAL,
};
use foreman_store::StoreError;
use thiserror::Error;

use crate::judge::JudgeError;

pub type CoordResult<T> = Result<T, CoordError>;

#[derive(Debug, Error)]
pub enum CoordError {
    #[error("invalid configuration: {0}")]
    Config(String),
    #[error("startup refused: {0}")]
    Startup(String),
    /// Admissions stopped between the decision and the action.
    #[error("admissions are frozen")]
    Frozen,
    #[error("an emergency stop is in force")]
    EmergencyStopped,
    #[error("unusable answer from {service}: {detail}")]
    Answer {
        service: &'static str,
        detail: String,
    },
    #[error(transparent)]
    Ipc(Box<IpcError>),
    #[error(transparent)]
    GitHub(Box<GitHubError>),
    #[error(transparent)]
    Store(Box<StoreError>),
    #[error(transparent)]
    Judge(#[from] JudgeError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl From<IpcError> for CoordError {
    fn from(error: IpcError) -> Self {
        Self::Ipc(Box::new(error))
    }
}

impl From<GitHubError> for CoordError {
    fn from(error: GitHubError) -> Self {
        Self::GitHub(Box::new(error))
    }
}

impl From<StoreError> for CoordError {
    fn from(error: StoreError) -> Self {
        Self::Store(Box::new(error))
    }
}

impl CoordError {
    pub(crate) fn answer(service: &'static str, detail: impl ToString) -> Self {
        Self::Answer {
            service,
            detail: detail.to_string(),
        }
    }

    fn remote_code(&self) -> Option<&str> {
        match self {
            Self::Ipc(error) => match &**error {
                IpcError::Remote { code, .. } => Some(code),
                _ => None,
            },
            _ => None,
        }
    }

    pub(crate) fn is_non_start(&self) -> bool {
        self.remote_code().is_some_and(|code| code != ERR_INTERNAL)
    }

    pub(crate) fn is_permanent_refusal(&self) -> bool {
        self.remote_code().is_some_and(|code| {
            [
                ERR_NOT_FOUND,
                ERR_FORBIDDEN,
                ERR_INVALID_PARAMS,
                ERR_OUTSIDE_GOAL,
            ]
            .contains(&code)
        })
    }

    pub(crate) fn is_refusal(&self) -> bool {
        self.remote_code().is_some()
    }
}
