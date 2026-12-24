//! History of one assessment while it runs: its screens in the database, its output in a transcript.
//!
//! Only the first record is required. Later failures are logged and never fail the assessment.

use std::fmt::Display;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use foreman_github::{ExposeSecret, SecretString};
use foreman_ipc::transcript::{
    CapturedOutput, CapturedStream, OutputEnd, PhaseSpans, Transcript, TranscriptScope,
};
use foreman_protocol::observability::{
    AssessmentScreen, CaptureStatus, QaPhase, QaPhases, ScreenPhase, ScreenStatus,
};
use foreman_protocol::redact::SecretScrubber;
use foreman_store::{
    AssessmentOutcome, NewQaAssessment, QaAssessmentEnd, ScreenResult, Store, StoreResult,
    UnfinishedScreen,
};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::PinnedScreen;
use super::screen::ScreenArtifacts;
use crate::error::{QaError, QaResult};
use crate::github_evidence::map_verdict_to_store;
use crate::pr_check::CaptureOutput;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Stage {
    #[default]
    Waiting,
    Started,
    Ended,
}

#[derive(Debug, Clone, Copy, Default)]
struct Progress {
    stage: Stage,
    phase: Option<ScreenPhase>,
    vision_invoked: bool,
}

struct RecordedScreen {
    tags: Value,
    private: Vec<SecretString>,
    progress: Mutex<Progress>,
}

/// Why an assessment ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssessmentConclusion {
    Finished,
    AlreadyAssessed,
    Failed { error_code: String },
    Cancelled { error_code: String, reason: String },
}

pub struct AssessmentRecorder {
    store: Store,
    assessment_id: String,
    transcript: Transcript,
    started: Instant,
    spans: Mutex<PhaseSpans<4>>,
    publishing: AtomicBool,
    secrets: Mutex<Vec<SecretString>>,
    screens: Vec<RecordedScreen>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Counts time towards a stage until it is dropped.
pub(super) struct StageTime<'a>(Option<(&'a AssessmentRecorder, QaPhase)>);

impl Drop for StageTime<'_> {
    fn drop(&mut self) {
        if let Some((recorder, stage)) = self.0 {
            let at = recorder.started.elapsed();
            lock(&recorder.spans).end(stage as usize, at);
        }
    }
}

const fn stage_of(phase: ScreenPhase) -> QaPhase {
    match phase {
        ScreenPhase::CaptureHead | ScreenPhase::CaptureBase => QaPhase::Capture,
        ScreenPhase::Baseline => QaPhase::Baseline,
        ScreenPhase::Vision => QaPhase::Vision,
        ScreenPhase::Publish => QaPhase::Publish,
    }
}

const fn error_code(error: &QaError) -> &'static str {
    match error {
        QaError::Capture(_) => "capture_failed",
        QaError::Vision(_) => "vision_failed",
        QaError::ImageDecode(_)
        | QaError::ImageEncode(_)
        | QaError::ImageBomb(_)
        | QaError::ImageDimensionMismatch { .. } => "image_error",
        QaError::PayloadCapExceeded(_) => "payload_too_large",
        QaError::InvalidInput { .. }
        | QaError::InvalidEvidenceRepo(_)
        | QaError::AppIdentityCollision(_) => "invalid_input",
        QaError::EvidenceVerification(_) => "evidence_error",
        QaError::RefConflict(_) | QaError::StaleHead { .. } => "conflict",
        QaError::GitHub(_) => "github_error",
        QaError::Store(_) => "store_error",
        QaError::Git(_) => "git_error",
        QaError::Json(_) => "invalid_json",
        QaError::Io(_) => "io_error",
    }
}

impl AssessmentRecorder {
    /// Records the assessment and all its `screens`, before any of them is captured. Only then
    /// calls `open`, because retention removes a transcript that no assessment is known to use.
    pub async fn begin(
        store: Store,
        open: impl FnOnce() -> Transcript,
        new: NewQaAssessment,
        screens: &[PinnedScreen],
    ) -> StoreResult<Arc<Self>> {
        let assessment_id = new.assessment_id.clone();
        store.insert_qa_assessment(new).await?;
        Ok(Arc::new(Self {
            store,
            assessment_id,
            transcript: open(),
            started: Instant::now(),
            spans: Mutex::default(),
            publishing: AtomicBool::new(false),
            secrets: Mutex::default(),
            screens: screens
                .iter()
                .enumerate()
                .map(|(index, PinnedScreen { spec, .. })| RecordedScreen {
                    tags: json!({
                        "screen_index": index,
                        "scenario_id": spec.scenario_id,
                        "review_id": spec.review_id,
                        "run_name": spec.run_name,
                        "viewport": spec.viewport_key,
                    }),
                    private: spec.private_contents.values().cloned().collect(),
                    progress: Mutex::default(),
                })
                .collect(),
        }))
    }

    /// Hides `secrets` from every record that is written from now on.
    pub fn protect<'a>(&self, secrets: impl IntoIterator<Item = &'a SecretString>) {
        lock(&self.secrets).extend(secrets.into_iter().cloned());
    }

    fn scope(&self, tags: Value) -> TranscriptScope {
        let secrets = lock(&self.secrets);
        let private = self.screens.iter().flat_map(|screen| &screen.private);
        let known = secrets.iter().chain(private);
        let scrubber = Arc::new(SecretScrubber::new(known.map(ExposeSecret::expose_secret)));
        TranscriptScope::new(self.transcript.clone(), tags, scrubber)
    }

    fn screen_scope(&self, index: u32, phase: &str) -> TranscriptScope {
        let mut tags = self.screens[index as usize].tags.clone();
        tags["phase"] = phase.into();
        self.scope(tags)
    }

    fn warn(&self, result: Result<(), impl Display>) {
        if let Err(error) = result {
            tracing::warn!(assessment_id = %self.assessment_id, %error, "cannot record a Visual QA assessment");
        }
    }

    fn time(&self, stage: QaPhase) -> StageTime<'_> {
        lock(&self.spans).begin(stage as usize, self.started.elapsed());
        StageTime(Some((self, stage)))
    }

    /// Starts publishing. Unless [`Self::published`] follows, that is where the assessment failed.
    pub(super) fn publishing(&self) -> StageTime<'_> {
        self.publishing.store(true, Ordering::SeqCst);
        self.time(QaPhase::Publish)
    }

    pub(super) fn published(&self) {
        self.publishing.store(false, Ordering::SeqCst);
    }

    /// Links the screen to its stored run.
    pub(super) async fn link_run(&self, index: usize, run_id: &str) {
        let index = u32::try_from(index).unwrap_or(u32::MAX);
        let id = &self.assessment_id;
        self.warn(self.store.link_qa_screen_run(id, index, run_id).await);
    }

    /// Writes how a screen ended in the database, once.
    fn end_screen(&self, screen: &AssessmentScreen) {
        let progress = &self.screens[screen.screen_index as usize].progress;
        if std::mem::replace(&mut lock(progress).stage, Stage::Ended) == Stage::Ended {
            return;
        }
        let scope = self.screen_scope(screen.screen_index, "meta");
        scope.event(
            "screen_end",
            json!({
                "status": screen.status,
                "verdict": screen.verdict,
                "failing_phase": screen.failing_phase,
                "vision_invoked": screen.vision_invoked,
                "error_code": screen.error_code,
            }),
        );
        if screen.status == ScreenStatus::Cancelled {
            scope.lose_output();
        }
    }

    /// Cuts off the screens that a worker left without a result. A worker that was stopped while
    /// it recorded one may still have succeeded, so the database decides.
    async fn cut_off_screens(&self) {
        let unfinished: Vec<_> = (0..)
            .zip(&self.screens)
            .filter_map(|(index, screen)| {
                let progress = *lock(&screen.progress);
                (progress.stage == Stage::Started).then_some(UnfinishedScreen {
                    index,
                    phase: progress.phase,
                    vision_invoked: progress.vision_invoked,
                })
            })
            .collect();
        if unfinished.is_empty() {
            return;
        }
        let cut_off: Vec<_> = unfinished.iter().map(|screen| screen.index).collect();
        let id = &self.assessment_id;
        match self.store.cut_off_qa_screens(id, unfinished).await {
            Ok(screens) => screens
                .iter()
                .filter(|screen| cut_off.contains(&screen.screen_index))
                .for_each(|screen| self.end_screen(screen)),
            Err(error) => {
                self.scope(json!({"phase": "meta"})).lose_output();
                self.warn(Err(error));
            }
        }
    }

    /// Records how the assessment ended, and that every screen without a result was cut off.
    pub async fn finish(&self, conclusion: AssessmentConclusion) {
        self.cut_off_screens().await;
        let publishing = self.publishing.load(Ordering::SeqCst);
        let scope = self.scope(json!({"phase": "meta"}));
        let (event, reason, outcome) = match conclusion {
            AssessmentConclusion::Finished => ("finished", None, AssessmentOutcome::Finished),
            AssessmentConclusion::AlreadyAssessed => {
                ("already_assessed", None, AssessmentOutcome::AlreadyAssessed)
            }
            AssessmentConclusion::Failed { error_code } => {
                let outcome = AssessmentOutcome::Failed {
                    error_code,
                    publishing,
                };
                ("failed", None, outcome)
            }
            AssessmentConclusion::Cancelled { error_code, reason } => {
                scope.lose_output();
                let outcome = AssessmentOutcome::Cancelled {
                    error_code,
                    publishing,
                };
                ("cancelled", Some(reason), outcome)
            }
        };
        let error_code = match &outcome {
            AssessmentOutcome::Failed { error_code, .. }
            | AssessmentOutcome::Cancelled { error_code, .. } => Some(error_code),
            AssessmentOutcome::Finished | AssessmentOutcome::AlreadyAssessed => None,
        };
        scope.event(
            "assessment_end",
            json!({
                "outcome": event,
                "error_code": error_code,
                "reason": reason,
                "publishing": publishing,
            }),
        );
        self.close(outcome).await;
    }

    async fn close(&self, outcome: AssessmentOutcome) {
        let at = self.started.elapsed();
        let phases = {
            let spans = lock(&self.spans);
            let ms = |stage: QaPhase| spans.elapsed_ms(stage as usize, at);
            QaPhases {
                capture_ms: ms(QaPhase::Capture),
                baseline_ms: ms(QaPhase::Baseline),
                vision_ms: ms(QaPhase::Vision),
                publish_ms: ms(QaPhase::Publish),
            }
        };
        let ended_at_ms = self.transcript.now_ms();
        let transcript = self.transcript.close();
        if transcript.status == CaptureStatus::WriteFailed {
            self.warn(transcript.error.map_or(Ok(()), Err));
        }
        let end = QaAssessmentEnd {
            outcome,
            ended_at_ms,
            duration_ms: u64::try_from(at.as_millis()).ok(),
            phases,
            capture_status: transcript.status,
            transcript_bytes: transcript.transcript_bytes,
            bytes_dropped: transcript.bytes_dropped,
        };
        let id = &self.assessment_id;
        self.warn(self.store.finish_qa_assessment(id, end).await);
    }
}

/// Records the work on one screen. The default records nothing.
#[derive(Clone, Default)]
pub(super) struct ScreenRecorder(Option<(Arc<AssessmentRecorder>, u32)>);

impl ScreenRecorder {
    pub(super) fn new(recorder: Option<&Arc<AssessmentRecorder>>, index: usize) -> Self {
        let index = u32::try_from(index).unwrap_or(u32::MAX);
        Self(recorder.map(|recorder| (Arc::clone(recorder), index)))
    }

    fn progress(&self) -> Option<MutexGuard<'_, Progress>> {
        let (recorder, index) = self.0.as_ref()?;
        Some(lock(&recorder.screens[*index as usize].progress))
    }

    /// Records that the first step of the screen begins.
    pub(super) async fn start(&self) {
        let Some((recorder, index)) = &self.0 else {
            return;
        };
        if let Some(mut progress) = self.progress() {
            progress.stage = Stage::Started;
        }
        let id = &recorder.assessment_id;
        recorder.warn(recorder.store.start_qa_screen(id, *index).await);
    }

    /// Enters a step. It stays the failing one until the next step begins.
    pub(super) fn enter(&self, phase: ScreenPhase) -> StageTime<'_> {
        if let Some(mut progress) = self.progress() {
            progress.phase = Some(phase);
        }
        match &self.0 {
            Some((recorder, _)) => recorder.time(stage_of(phase)),
            None => StageTime(None),
        }
    }

    /// Writes how a capture ended, with its already sanitized `summary`.
    pub(super) fn captured(
        &self,
        phase: ScreenPhase,
        result: &QaResult<CaptureOutput>,
        (summary, clipped): (&str, bool),
    ) {
        let Some((recorder, index)) = &self.0 else {
            return;
        };
        let scope = recorder.screen_scope(*index, phase.as_str());
        let output = match result {
            Ok(output) => output,
            Err(error) => {
                scope.event("capture_end", json!({"error_code": error_code(error)}));
                scope.lose_output();
                return;
            }
        };
        scope.event(
            "capture_end",
            json!({
                "exit_code": output.exit_code,
                "timed_out": output.timed_out,
                "screenshot": output.screenshot_png.is_some(),
            }),
        );
        if summary.is_empty() && !output.timed_out {
            return;
        }
        let line_end = if clipped { "" } else { "\n" };
        scope.output(CapturedOutput {
            stdout: CapturedStream {
                bytes: format!("{summary}{line_end}").as_bytes(),
                truncated: clipped,
            },
            stderr: CapturedStream {
                bytes: b"",
                truncated: false,
            },
            end: if output.timed_out {
                OutputEnd::Stopped
            } else {
                OutputEnd::Exited
            },
        });
    }

    /// Returns where the vision model that is about to run writes its output.
    pub(super) fn invoke_vision(&self) -> TranscriptScope {
        if let Some(mut progress) = self.progress() {
            progress.vision_invoked = true;
        }
        self.0
            .as_ref()
            .map(|(recorder, index)| recorder.screen_scope(*index, ScreenPhase::Vision.as_str()))
            .unwrap_or_default()
    }

    /// Records the result of the screen, before the other screens can discard it.
    pub(super) async fn settle(&self, result: &QaResult<ScreenArtifacts>) {
        let Some((recorder, index)) = &self.0 else {
            return;
        };
        let Progress {
            phase,
            vision_invoked,
            ..
        } = *lock(&recorder.screens[*index as usize].progress);
        let result = match result {
            Ok(artifacts) => {
                ScreenResult::Assessed(map_verdict_to_store(artifacts.summary.verdict))
            }
            Err(error) => ScreenResult::Failed {
                phase,
                error_code: error_code(error),
            },
        };
        let id = &recorder.assessment_id;
        let recorded = recorder
            .store
            .finish_qa_screen(id, *index, result, vision_invoked)
            .await;
        match recorded {
            Ok(Some(screen)) => recorder.end_screen(&screen),
            Ok(None) => {}
            Err(error) => recorder.warn(Err(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::future::Future;
    use std::path::Path;
    use std::pin::pin;
    use std::sync::mpsc;
    use std::task::{Context, Waker};

    use foreman_ipc::transcript::TranscriptDir;
    use foreman_protocol::observability::AssessmentTargetKind;
    use foreman_store::NewQaAssessmentScreen;
    use uuid::Uuid;

    use super::*;
    use crate::test_support::sample_screen_spec;

    const DISCARDED: &str = "unterminated-model-fragment";

    fn assessment() -> (NewQaAssessment, [PinnedScreen; 1]) {
        let review = "1".repeat(64);
        let spec = sample_screen_spec("home", review.clone(), review, Vec::new());
        let new = NewQaAssessment {
            assessment_id: Uuid::nil().to_string(),
            request_task_id: "task".into(),
            repo: "acme/app".into(),
            pr: 3,
            head_sha: "a".repeat(40),
            base_sha: "b".repeat(40),
            target_kind: AssessmentTargetKind::PrScreens,
            corr_issue: None,
            corr_attempt_id: None,
            harness: None,
            model: None,
            effort: None,
            started_at_ms: 5,
            screens: vec![NewQaAssessmentScreen {
                scenario_id: spec.scenario_id.clone(),
                review_id: spec.review_id.clone(),
                run_name: spec.run_name.clone(),
                viewport_key: spec.viewport_key.clone(),
            }],
        };
        let recipe_revision = None;
        (
            new,
            [PinnedScreen {
                spec,
                recipe_revision,
            }],
        )
    }

    async fn begin(store: &Store, root: &Path) -> Arc<AssessmentRecorder> {
        let dir = TranscriptDir::new(root.to_owned());
        let open = || Transcript::open(&dir, Uuid::nil(), 1 << 20, || 9);
        let (new, screens) = assessment();
        AssessmentRecorder::begin(store.clone(), open, new, &screens)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn an_assessment_that_is_not_recorded_opens_no_transcript() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join("qad.db")).unwrap();
        let (new, screens) = assessment();
        store.insert_qa_assessment(new.clone()).await.unwrap();
        let opened = Cell::new(false);
        let open = || {
            opened.set(true);
            let dir = TranscriptDir::new(tmp.path().join("transcripts"));
            Transcript::open(&dir, Uuid::nil(), 1 << 20, || 9)
        };
        let begun = AssessmentRecorder::begin(store.clone(), open, new, &screens).await;
        assert!(begun.is_err());
        assert!(!opened.get());
        store.shutdown().await.unwrap();
    }

    #[derive(Debug, Clone, Copy)]
    enum Interruption {
        None,
        BeforeTheWrite,
        WhileTheWriteIsQueued,
        TheWriteFails,
    }

    #[tokio::test]
    async fn an_interrupted_screen_ends_alike_in_the_database_and_the_transcript() {
        for (interruption, status, error_code) in [
            (
                Interruption::None,
                ScreenStatus::Failed,
                Some("vision_failed"),
            ),
            (Interruption::BeforeTheWrite, ScreenStatus::Cancelled, None),
            (
                Interruption::WhileTheWriteIsQueued,
                ScreenStatus::Failed,
                Some("vision_failed"),
            ),
            (Interruption::TheWriteFails, ScreenStatus::Cancelled, None),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let store = Store::open(tmp.path().join("qad.db")).unwrap();
            let root = tmp.path().join("transcripts");
            let recorder = begin(&store, &root).await;
            let screen = ScreenRecorder::new(Some(&recorder), 0);
            screen.start().await;
            drop(screen.enter(ScreenPhase::Vision));
            let _ = screen.invoke_vision();
            let result = Err(QaError::Vision(DISCARDED.into()));
            match interruption {
                Interruption::None => screen.settle(&result).await,
                Interruption::BeforeTheWrite => drop(screen.settle(&result)),
                Interruption::WhileTheWriteIsQueued => {
                    let (release, gate) = mpsc::channel::<()>();
                    let mut busy = pin!(store.write_tx(move |_| {
                        let _ = gate.recv();
                        Ok(())
                    }));
                    let mut context = Context::from_waker(Waker::noop());
                    assert!(busy.as_mut().poll(&mut context).is_pending());
                    {
                        let mut settling = pin!(screen.settle(&result));
                        assert!(settling.as_mut().poll(&mut context).is_pending());
                    }
                    drop(release);
                    busy.await.unwrap();
                }
                Interruption::TheWriteFails => {
                    let refuse = "CREATE TRIGGER refuse BEFORE UPDATE ON qa_assessment_screens
                                  WHEN NEW.status = 'failed'
                                  BEGIN SELECT RAISE(ABORT, 'refused'); END";
                    store
                        .write_tx(move |tx| Ok(tx.execute_batch(refuse)?))
                        .await
                        .unwrap();
                    screen.settle(&result).await;
                }
            }
            recorder
                .finish(AssessmentConclusion::Failed {
                    error_code: "qa_error".into(),
                })
                .await;

            let id = Uuid::nil().to_string();
            let detail = store.qa_assessment_detail(&id).await.unwrap().unwrap();
            let row = &detail.screens[0];
            assert_eq!(row.status, status, "{interruption:?}");
            assert_eq!(row.failing_phase, Some(ScreenPhase::Vision));
            assert!(row.vision_invoked);
            assert_eq!(row.error_code.as_deref(), error_code);
            assert_eq!(detail.assessment.vision_invoked, 1);

            let stored = std::fs::read_to_string(root.join(format!("{id}.jsonl"))).unwrap();
            assert!(!stored.contains(DISCARDED), "{stored}");
            let ends: Vec<Value> = stored
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .filter(|record: &Value| record["event"] == "screen_end")
                .collect();
            assert_eq!(ends.len(), 1, "{interruption:?}");
            for (field, expected) in [
                ("status", json!(row.status)),
                ("failing_phase", json!("vision")),
                ("vision_invoked", json!(true)),
                ("error_code", json!(error_code)),
            ] {
                assert_eq!(ends[0][field], expected, "{interruption:?} {field}");
            }
            store.shutdown().await.unwrap();
        }
    }
}
