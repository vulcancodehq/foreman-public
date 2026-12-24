//! Foreman v2 isolated visual QA daemon (`foreman-qad`).
//!
//! Runs as OS user `vulcan-qa` and enforces dual-socket channel separation via kernel
//! peer credentials (`getpeereid`/`LOCAL_PEERPID` on macOS/BSD, `SO_PEERCRED` on Linux):
//! - `/var/run/foreman/qa/qa-lane.sock` ([`peer::QaChannel::Lane`]): lanes and founder may call
//!   only `qa.ping`, `qa.publish`, `qa.gate`, and `qa.status`.
//!   For lane peers, every operation except `qa.ping` needs the lane's `FOREMAN_LANE_CAP` and a
//!   pull request of its issue.
//! - `/var/run/foreman/qa/qa-founder.sock` ([`peer::QaChannel::Founder`]): the founder may call
//!   all lane-channel operations plus `qa.assess`, `qa.cancel` and the reads of the assessment
//!   history: `qa.list_assessments`, `qa.assessment_detail` and `qa.transcript`.

pub use foreman_github;
pub use foreman_qa;
pub use foreman_store;
pub use secrecy;

pub mod broker;
pub mod config;
pub mod diag_client;
pub mod peer;
pub mod rpc;
pub mod service;
pub mod vision_backend;
