use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};

use tokio::sync::{mpsc, oneshot, watch};

use super::{JobFailure, ReviewTrack, ReviewerService, SplitResponses};
use crate::backend::{
    BackendError, BoxFuture, Question, ReviewBackend, ReviewBackendOutput, ReviewBackendRequest,
    ReviewerAnswer,
};
use crate::broker::UnixReviewerBrokerClient;
use crate::config::{PairConfigLayer, ReviewerConfig};
use crate::prompt::Blocks;
use crate::rpc::ERR_BACKEND_ERROR;
use crate::split::Concern;
use crate::store::{JobState, ReviewVerdict};

struct GatedBackend(mpsc::UnboundedSender<oneshot::Sender<()>>);

impl ReviewBackend for GatedBackend {
    fn execute<'a>(
        &'a self,
        _request: ReviewBackendRequest,
        _cancel: watch::Receiver<Option<String>>,
    ) -> BoxFuture<'a, Result<ReviewBackendOutput, BackendError>> {
        let (release, wait) = oneshot::channel();
        self.0.send(release).unwrap();
        Box::pin(async move {
            wait.await.unwrap();
            Ok(ReviewBackendOutput {
                answer: ReviewerAnswer::Review {
                    verdict: ReviewVerdict::Approve,
                    summary: "ok".to_owned(),
                    findings: Vec::new(),
                    resolutions: Vec::new(),
                },
                session_id: None,
            })
        })
    }
}

#[derive(Default)]
struct WakeFlag(AtomicBool);

impl Wake for WakeFlag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn busy_backend_slots_wait_and_wake_for_cancellation_or_capacity() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("roles.json"),
        br#"{"version":1,"revision":1,"updated_at":"2026-12-15T00:00:00Z","roles":{"reviewer":{"model":"gpt-6.2-sol","effort":"high"}}}"#,
    )
    .unwrap();
    let config = ReviewerConfig::from_layers(
        PairConfigLayer {
            max_concurrent_sessions: Some(1),
            api_base_url: Some("https://api.invalid".to_owned()),
            git_base_url: Some("https://git.invalid".to_owned()),
            ..PairConfigLayer::default()
        },
        None,
        temp.path(),
    )
    .unwrap();
    let broker = Arc::new(UnixReviewerBrokerClient::new(
        temp.path().join("broker.sock"),
    ));
    let (started, mut sessions) = mpsc::unbounded_channel();
    let svc = Arc::new(
        ReviewerService::with_system_defaults(config, broker, Arc::new(GatedBackend(started)))
            .unwrap(),
    );
    assert_eq!(svc.github.api_base_url().host_str(), Some("api.invalid"));
    let slug = foreman_git::RepoSlug::parse("acme/app").unwrap();
    assert_eq!(
        svc.workspaces.remote_url_for(&slug),
        "https://git.invalid/acme/app.git"
    );
    let profile = svc.config().select_reviewer(None).unwrap();
    let track = ReviewTrack::new(&profile, "acme/app", 1);
    let request = |id: &str| {
        svc.backend_request(
            (track, id.to_owned(), Question::Review),
            temp.path(),
            (Blocks::new(String::new()), None),
            Default::default(),
        )
    };
    let (_keep_open, active_cancel) = watch::channel(None);
    let mut context = Context::from_waker(Waker::noop());
    let mut active = Box::pin(svc.execute_backend(request("active"), &active_cancel));
    assert!(active.as_mut().poll(&mut context).is_pending());
    let release_active = sessions.try_recv().unwrap();

    for reason in [Some("cancelled".to_owned()), None] {
        let (cancel, cancelled) = watch::channel(None);
        let mut waiting = Box::pin(svc.execute_backend(request("cancelled"), &cancelled));
        let wake_flag = Arc::new(WakeFlag::default());
        let waker = Waker::from(Arc::clone(&wake_flag));
        let mut context = Context::from_waker(&waker);
        assert!(waiting.as_mut().poll(&mut context).is_pending());
        assert!(sessions.try_recv().is_err());

        if reason.is_some() {
            cancel.send(reason).unwrap();
        } else {
            drop(cancel);
        }
        assert!(wake_flag.0.load(Ordering::Relaxed));
        assert!(matches!(
            waiting.as_mut().poll(&mut context),
            Poll::Ready(Err(BackendError::Cancelled))
        ));
        assert!(sessions.try_recv().is_err());
    }

    let mut next = Box::pin(svc.execute_backend(request("next"), &active_cancel));
    assert!(next.as_mut().poll(&mut context).is_pending());
    assert!(sessions.try_recv().is_err());
    release_active.send(()).unwrap();
    assert!(matches!(
        active.as_mut().poll(&mut context),
        Poll::Ready(Ok(_))
    ));
    assert!(next.as_mut().poll(&mut context).is_pending());
    sessions.try_recv().unwrap().send(()).unwrap();
    assert!(matches!(
        next.as_mut().poll(&mut context),
        Poll::Ready(Ok(_))
    ));

    drop((active, next));
    svc.shutdown().await;
}

#[test]
fn any_failed_concern_fails_the_split() {
    let [correctness, security, compatibility] = Concern::ALL;
    for failed in [
        &[][..],
        &[correctness],
        &[security],
        &[compatibility],
        &[correctness, security],
        &[correctness, security, compatibility],
    ] {
        let results = Concern::ALL
            .map(|concern| {
                let result = if failed.contains(&concern) {
                    Err(JobFailure::failed(
                        ERR_BACKEND_ERROR,
                        format!("{concern} diagnostic"),
                    ))
                } else {
                    Ok(ReviewBackendOutput {
                        answer: ReviewerAnswer::Review {
                            verdict: ReviewVerdict::Approve,
                            summary: "ok".to_owned(),
                            findings: Vec::new(),
                            resolutions: Vec::new(),
                        },
                        session_id: None,
                    })
                };
                (concern, result)
            })
            .into();
        match SplitResponses::aggregate("job", results) {
            Ok(responses) => {
                assert!(failed.is_empty(), "{failed:?}");
                assert_eq!(responses.summaries.len(), 3);
            }
            Err(failure) => {
                assert_eq!(failure.state, JobState::Failed);
                for concern in Concern::ALL {
                    assert_eq!(
                        failure.message.contains(&concern.to_string()),
                        failed.contains(&concern),
                        "{failed:?}: {}",
                        failure.message
                    );
                }
            }
        }
    }
}
