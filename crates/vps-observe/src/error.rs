use thiserror::Error;

/// Why a request got no complete answer. No variant carries text of the caller or of a child.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ObserveError {
    #[error("arguments: this program takes no arguments")]
    Arguments,
    #[error("busy: every slot is in use or was started too recently")]
    Busy,
    #[error("slots_unavailable: the slot directory cannot be used")]
    SlotsUnavailable,
    #[error("request_timeout: no complete request arrived in time")]
    RequestTimeout,
    #[error("request_too_large: the request exceeds 4096 bytes")]
    RequestTooLarge,
    #[error("invalid_request: expected exactly one supported JSON request")]
    InvalidRequest,
    #[error("host_config_unavailable: the host inventory is missing, unsafe or invalid")]
    HostConfigUnavailable,
    #[error("transcript_disabled: the policy does not grant this transcript")]
    TranscriptDisabled,
    #[error("policy_revoked: the policy no longer grants this transcript")]
    PolicyRevoked,
    #[error("not_found: the container does not exist")]
    NotFound,
    #[error("unsupported_host: the host does not provide its metrics")]
    UnsupportedHost,
    #[error("source_failed: the source command failed")]
    SourceFailed,
    #[error("source_timeout: the source command took too long")]
    SourceTimeout,
    #[error("source_invalid: the source answered in an unknown form")]
    SourceInvalid,
    #[error("write_timeout: the reader stopped reading")]
    WriteTimeout,
    #[error("disconnected: the reader is gone")]
    Disconnected,
    #[error("terminated: a signal ended the request")]
    Terminated,
    #[error("io: a system call failed")]
    Io,
}
