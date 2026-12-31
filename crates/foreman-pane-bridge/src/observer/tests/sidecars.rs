use foreman_protocol::observability::{AssessmentStatus, CaptureStatus, TranscriptStatus};

use super::*;
use crate::model::{OscApp, ReviewState, SidecarRow, SidecarStatus, SidecarTranscript};

const EVERY: i64 = 12_000;

fn review(n: u8, state: ReviewState) -> SidecarRow {
    SidecarRow {
        id: attempt(n),
        repo: REPO.to_owned(),
        pr: Some(9),
        origin_issue: None,
        corr_issue: None,
        harness: None,
        model: None,
        error: None,
        status: SidecarStatus::Review {
            is_discussion: false,
            round: 2,
            state,
            phase: None,
            verdict: None,
        },
    }
}

fn qa(n: u8, status: AssessmentStatus) -> SidecarRow {
    SidecarRow {
        status: SidecarStatus::Qa {
            status,
            passed: 1,
            failed: 2,
            total: 3,
        },
        ..review(n, ReviewState::Queued)
    }
}

fn page(status: TranscriptStatus, texts: &[&str], cursor: Option<&str>) -> SidecarTranscript {
    let records = texts.iter().map(|text| record(1, 1, text).lines);
    SidecarTranscript {
        status,
        capture_status: Some(CaptureStatus::Complete),
        records: records.collect(),
        next_cursor: cursor.map(str::to_owned),
        full_snapshot: false,
    }
}

fn eof(texts: &[&str], cursor: &str) -> SidecarTranscript {
    page(TranscriptStatus::Eof, texts, Some(cursor))
}

fn whole(texts: &[&str]) -> SidecarTranscript {
    SidecarTranscript {
        full_snapshot: true,
        ..page(TranscriptStatus::Eof, texts, None)
    }
}

/// The cursor of each transcript that is asked for.
fn asked(effects: &[Effect]) -> Vec<Option<&str>> {
    let cursors = effects.iter().filter_map(|effect| match effect {
        Effect::Ask(Query::Transcript { cursor, .. }) => Some(cursor.as_deref()),
        _ => None,
    });
    cursors.collect()
}

impl Rig {
    fn with_sidecars() -> Self {
        let mut rig = Self::with_lanes(&[]);
        rig.observer.config.sidecar_ms = Some(EVERY);
        rig.restart();
        rig.send(Input::Tick);
        rig.send(snapshot(10, vec![]));
        rig
    }

    fn list(&mut self, rows: &[SidecarRow]) -> Vec<Effect> {
        self.send(Input::Sidecars(Some(SidecarSnapshot {
            rows: rows.to_vec(),
            failures: vec![],
        })))
    }

    fn answer(&mut self, page: SidecarTranscript) -> Vec<Effect> {
        self.transcript(TranscriptAnswer::Page(page))
    }

    /// Answers for the review job 1.
    fn transcript(&mut self, answer: TranscriptAnswer) -> Vec<Effect> {
        self.send(Input::Transcript(AgentId::review(attempt(1)), answer))
    }

    fn sidecar(&self, id: &AgentId) -> Option<(AgentState, String)> {
        let views = self.observer.views(self.now);
        let view = views.get(id)?;
        Some((view.state, view.message.clone()))
    }

    fn review(&self) -> Option<(AgentState, String)> {
        self.sidecar(&AgentId::review(attempt(1)))
    }
}

#[test]
fn every_job_state_has_an_honest_label() {
    use AgentState::{Blocked, Done, Error, Working};
    let change = |state, phase: Option<&str>, verdict: Option<&str>, error: Option<&str>| {
        let mut row = review(1, state);
        row.error = error.map(str::to_owned);
        row.status = SidecarStatus::Review {
            is_discussion: false,
            round: 2,
            state,
            phase: phase.map(str::to_owned),
            verdict: verdict.map(str::to_owned),
        };
        row
    };
    let discussion = |state| {
        let mut row = review(1, state);
        if let SidecarStatus::Review { is_discussion, .. } = &mut row.status {
            *is_discussion = true;
        }
        row
    };
    let mut failed = qa(1, AssessmentStatus::Failed);
    failed.error = Some("timeout".to_owned());
    for (row, state, message) in [
        (
            change(ReviewState::Queued, None, None, None),
            Working,
            "review queued (PR #9 r2)",
        ),
        (
            change(ReviewState::Running, None, None, None),
            Working,
            "reviewing (PR #9 r2)",
        ),
        (
            change(ReviewState::Running, Some("backend"), None, None),
            Working,
            "reviewing (PR #9 r2, backend)",
        ),
        (
            change(
                ReviewState::Completed,
                Some("publish"),
                Some("approve"),
                None,
            ),
            Done,
            "review approve (PR #9 r2)",
        ),
        (
            change(ReviewState::Failed, None, None, Some("backend_error")),
            Error,
            "review failed (backend_error)",
        ),
        (
            change(ReviewState::Stale, None, None, None),
            Done,
            "review stale",
        ),
        (
            change(ReviewState::Cancelled, None, None, None),
            Done,
            "review cancelled",
        ),
        (
            discussion(ReviewState::Queued),
            Working,
            "discuss queued (PR #9 r2)",
        ),
        (
            discussion(ReviewState::Completed),
            Done,
            "discuss completed (PR #9 r2)",
        ),
        (
            qa(1, AssessmentStatus::Running),
            Working,
            "QA running (1/3)",
        ),
        (
            qa(1, AssessmentStatus::Completed),
            Done,
            "QA completed (1/3)",
        ),
        (
            qa(1, AssessmentStatus::AlreadyAssessed),
            Done,
            "QA already_assessed (1/3)",
        ),
        (qa(1, AssessmentStatus::Skipped), Done, "QA skipped (1/3)"),
        (
            qa(1, AssessmentStatus::Partial),
            Blocked,
            "QA partial (1/3, 2 failed)",
        ),
        (failed, Error, "QA failed (timeout)"),
        (qa(1, AssessmentStatus::Cancelled), Error, "QA cancelled"),
        (
            qa(1, AssessmentStatus::Interrupted),
            Error,
            "QA interrupted",
        ),
    ] {
        let entry = SidecarEntry::new(row);
        assert_eq!((entry.state(), entry.message().as_str()), (state, message));
    }
}

#[test]
fn a_job_shows_the_app_that_its_summary_names() {
    let agy = Some(ExportHarness::Agy);
    for (harness, model, app) in [
        (None, None, OscApp::Foreman),
        (agy, Some("gemini-3-pro"), OscApp::Antigravity),
        (agy, Some("deepseek/v4"), OscApp::Deepseek),
    ] {
        for row in [
            review(1, ReviewState::Running),
            qa(1, AssessmentStatus::Running),
        ] {
            let model = model.map(str::to_owned);
            let row = SidecarRow {
                harness,
                model,
                ..row
            };
            assert_eq!(SidecarEntry::new(row).view(None).app, app);
        }
    }
}

#[test]
fn job_names_prefer_the_issue_and_never_cut_the_round() {
    let (none, max) = (None::<u64>, Some(u64::MAX));
    let reviewing = |is_discussion, round| SidecarStatus::Review {
        is_discussion,
        round,
        state: ReviewState::Running,
        phase: None,
        verdict: None,
    };
    let qa = || qa(1, AssessmentStatus::Running).status;
    for (status, [origin_issue, corr_issue, pr], slug) in [
        (
            reviewing(false, 2),
            [Some(3), Some(4), Some(9)],
            "pros-review-3-2",
        ),
        (
            reviewing(false, 2),
            [none, Some(4), Some(9)],
            "pros-review-4-2",
        ),
        (
            reviewing(false, 2),
            [none, none, Some(9)],
            "pros-review-pr9-2",
        ),
        (reviewing(false, 2), [none; 3], "pros-review-2"),
        (
            reviewing(true, 1),
            [Some(3), none, Some(9)],
            "pros-discuss-3-1",
        ),
        (
            reviewing(true, 1),
            [none, none, Some(9)],
            "pros-discuss-pr9-1",
        ),
        (reviewing(true, 1), [none; 3], "pros-discuss-1"),
        (qa(), [none, Some(4), Some(9)], "pros-qa-4"),
        (qa(), [none, none, Some(9)], "pros-qa-pr9"),
        (qa(), [none; 3], "pros-qa"),
        (
            reviewing(false, u32::MAX),
            [max; 3],
            "pros-review-551615-4294967295",
        ),
        (
            reviewing(false, u32::MAX),
            [none, none, max],
            "pros-review-pr1615-4294967295",
        ),
        (
            reviewing(true, u32::MAX),
            [max; 3],
            "pros-discuss-51615-4294967295",
        ),
        (
            reviewing(true, u32::MAX),
            [none, none, max],
            "pros-discuss-pr615-4294967295",
        ),
        (qa(), [max; 3], "pros-qa-18446744073709551615"),
        (qa(), [none, none, max], "pros-qa-pr8446744073709551615"),
    ] {
        let mut rig = Rig::with_sidecars();
        rig.list(&[SidecarRow {
            repo: "vulcancodehq/prospector".to_owned(),
            pr,
            origin_issue,
            corr_issue,
            status,
            ..review(1, ReviewState::Running)
        }]);
        let views = rig.observer.views(rig.now);
        let slugs: Vec<_> = views.values().map(|view| view.slug.as_str()).collect();
        assert_eq!(slugs, [slug]);
        assert!(slug.len() <= 29, "{slug}");
    }
}

#[test]
fn only_a_job_that_runs_gets_a_pane_and_an_ended_one_never_returns() {
    let mut rig = Rig::with_sidecars();
    let mut foreign = review(4, ReviewState::Running);
    foreign.repo = "acme/other".to_owned();
    rig.observer.config.repo = Some("Acme/App".to_owned());
    let ended = [
        review(2, ReviewState::Completed),
        qa(3, AssessmentStatus::Partial),
        foreign,
    ];
    rig.list(&ended);
    assert_eq!(rig.panes(), 0);
    rig.list(&[
        review(1, ReviewState::Queued),
        qa(1, AssessmentStatus::Running),
    ]);
    assert_eq!(rig.panes(), 2, "both kinds can have the same ID");

    rig.send(Input::Dismissed(AgentId::review(attempt(1))));
    assert!(rig.review().is_some(), "a running job cannot be dismissed");
    let over = [
        review(1, ReviewState::Completed),
        qa(1, AssessmentStatus::Partial),
    ];
    rig.list(&over);
    assert_eq!(rig.review().unwrap().0, AgentState::Done);
    rig.send(Input::Dismissed(AgentId::review(attempt(1))));
    rig.list(&over);
    assert_eq!(rig.review(), None);
    rig.restart();
    rig.list(&over);
    assert_eq!((rig.panes(), rig.review()), (1, None));
    rig.wait(DONE_MS);
    assert_eq!(rig.panes(), 1, "a blocked pane stays longer");
    rig.wait(24 * 60 * MINUTE);
    rig.list(&over);
    assert_eq!(rig.panes(), 0);
}

#[test]
fn a_transcript_is_read_after_its_cursor_and_once_more_after_the_job() {
    let mut rig = Rig::with_sidecars();
    let effects = rig.list(&[review(1, ReviewState::Running)]);
    assert_eq!(asked(&effects), [None]);
    assert_eq!(texts(&effects).len(), 1, "a note says when output appears");

    let more = rig.answer(page(TranscriptStatus::Ok, &["a", "b"], Some("c2")));
    assert_eq!(
        (texts(&more), asked(&more)),
        (vec!["a", "b"], vec![Some("c2")])
    );
    let end = rig.answer(eof(&["c"], "c3"));
    assert_eq!((texts(&end), asked(&end)), (vec!["c"], vec![]));
    assert!(asked(&rig.wait(EVERY - 1)).is_empty());
    assert_eq!(asked(&rig.wait(1)), [Some("c3")]);

    let ended = rig.list(&[review(1, ReviewState::Completed)]);
    assert!(asked(&ended).is_empty(), "one read is still running");
    let last = rig.answer(eof(&[], "c3"));
    assert_eq!(asked(&last), [Some("c3")], "it can have missed the end");
    let mut open = eof(&["d"], "c4");
    open.capture_status = Some(CaptureStatus::Active);
    assert_eq!(texts(&rig.answer(open)), ["d"]);
    assert_eq!(asked(&rig.wait(EVERY)), [Some("c4")], "it is still written");
    assert_eq!(texts(&rig.answer(eof(&["end"], "c5"))), ["end"]);
    assert!(asked(&rig.wait(EVERY)).is_empty());
}

#[test]
fn a_job_that_ends_between_reads_is_read_at_once() {
    let mut rig = Rig::with_sidecars();
    rig.list(&[review(1, ReviewState::Running)]);
    rig.answer(eof(&[], "c1"));
    let ended = rig.list(&[review(1, ReviewState::Failed)]);
    assert_eq!(asked(&ended), [Some("c1")]);
    assert_eq!(texts(&rig.answer(eof(&["why"], "c2"))), ["why"]);
    assert!(asked(&rig.wait(EVERY)).is_empty());
}

#[test]
fn whole_transcripts_show_each_record_once() {
    let mut rig = Rig::with_sidecars();
    rig.list(&[review(1, ReviewState::Running)]);
    let mut seen = Vec::new();
    for records in [&[][..], &["a", "a"], &["a", "a"], &["a", "a", "b"], &["a"]] {
        let effects = rig.answer(whole(records));
        seen.extend(texts(&effects).into_iter().map(str::to_owned));
        assert_eq!(asked(&rig.wait(EVERY)), [None]);
    }
    assert_eq!(seen, ["a", "a", "b"]);
}

#[test]
fn records_and_not_their_lines_are_counted_between_whole_transcripts() {
    let mut rig = Rig::with_sidecars();
    rig.list(&[review(1, ReviewState::Running)]);
    let stored: [&[&str]; 5] = [&[], &["one"], &["p1", "", "p2", "tool"], &[], &["last"]];
    let mut seen = Vec::new();
    for count in [0, 1, 1, 2, 3, 3, 4, 2, 5, 5] {
        let mut answer = whole(&[]);
        answer.records = stored[..count]
            .iter()
            .map(|lines| lines.iter().map(|text| LogLine::meta(*text)).collect())
            .collect();
        seen.extend(texts(&rig.answer(answer)).into_iter().map(str::to_owned));
        rig.wait(EVERY);
    }
    assert_eq!(seen, stored.concat());
}

#[test]
fn a_page_that_cannot_be_continued_shows_nothing_and_is_read_again() {
    use TranscriptStatus::{Eof, Ok};
    for malformed in [
        page(Ok, &["b"], None),
        page(Ok, &[], None),
        page(Ok, &["b"], Some("c1")),
        page(Eof, &["b"], None),
        page(Eof, &["b"], Some("c1")),
    ] {
        let mut rig = Rig::with_sidecars();
        rig.list(&[review(1, ReviewState::Running)]);
        assert_eq!(texts(&rig.answer(eof(&["a"], "c1"))), ["a"]);
        assert_eq!(asked(&rig.wait(EVERY)), [Some("c1")]);
        let refused = rig.answer(malformed.clone());
        assert!(texts(&refused).is_empty(), "{malformed:?}");
        assert!(asked(&refused).is_empty(), "no hot loop: {malformed:?}");
        assert_eq!(asked(&rig.wait(EVERY)), [Some("c1")], "{malformed:?}");
        let valid = rig.answer(eof(&["b", "c"], "c3"));
        assert_eq!(texts(&valid), ["b", "c"], "{malformed:?}");

        rig.list(&[review(1, ReviewState::Completed)]);
        assert!(texts(&rig.answer(page(Eof, &[], None))).is_empty());
        let after = rig.wait(EVERY);
        assert!(asked(&after).is_empty(), "an empty end needs no cursor");
    }
}

#[test]
fn a_stale_cursor_starts_again_once_and_repeats_no_line() {
    let stale = || page(TranscriptStatus::StaleCursor, &[], None);
    let mut rig = Rig::with_sidecars();
    rig.list(&[review(1, ReviewState::Running)]);
    rig.answer(eof(&["a", "b"], "c2"));
    assert_eq!(asked(&rig.wait(EVERY)), [Some("c2")]);
    assert_eq!(asked(&rig.answer(stale())), [None]);
    let again = rig.answer(page(TranscriptStatus::Ok, &["a"], Some("d1")));
    assert_eq!((texts(&again), asked(&again)), (vec![], vec![Some("d1")]));
    assert!(asked(&rig.answer(stale())).is_empty(), "no hot loop");
    assert_eq!(asked(&rig.wait(EVERY)), [None]);
    assert_eq!(texts(&rig.answer(eof(&["a", "b", "c"], "d3"))), ["c"]);

    rig.wait(EVERY);
    rig.list(&[review(1, ReviewState::Completed)]);
    let mut reads = 0;
    while reads < 100
        && !asked(&rig.answer(stale())).is_empty() | !asked(&rig.wait(EVERY)).is_empty()
    {
        reads += 1;
    }
    assert!(reads < 10, "a transcript that never settles is given up");
}

#[test]
fn a_transcript_that_cannot_be_read_ends_with_its_job_only() {
    let unavailable = || TranscriptAnswer::Page(page(TranscriptStatus::Unavailable, &[], None));
    let pruned = || TranscriptAnswer::Page(page(TranscriptStatus::Pruned, &[], None));
    type Answer = fn() -> TranscriptAnswer;
    let cases: [(Answer, usize, usize, &str); 4] = [
        (
            || TranscriptAnswer::Refused,
            0,
            0,
            "transcript disabled by host policy",
        ),
        (
            || TranscriptAnswer::Failed,
            3,
            5,
            "[transcript could not be read]",
        ),
        (unavailable, 3, 1, "[transcript unavailable]"),
        (pruned, 0, 1, "[transcript pruned]"),
    ];
    for (answer, live_reads, last_reads, note) in cases {
        let mut rig = Rig::with_sidecars();
        rig.list(&[review(1, ReviewState::Running)]);
        let mut notes = texts(&rig.transcript(answer())).len();
        for _ in 0..3 {
            let reads = asked(&rig.wait(MAX_BACKOFF_MS)).len();
            assert_eq!(reads, live_reads.min(1), "{note}");
            notes += texts(&rig.transcript(answer())).len();
        }
        assert_eq!(notes, usize::from(live_reads == 0), "{note}");
        let mut effects = rig.list(&[review(1, ReviewState::Completed)]);
        let mut reads = 0;
        while !asked(&effects).is_empty() {
            reads += 1;
            effects = rig.transcript(answer());
            if texts(&effects).is_empty() {
                effects = rig.wait(MAX_BACKOFF_MS);
            } else {
                assert_eq!(texts(&effects), [note]);
            }
        }
        assert_eq!(reads, last_reads, "{note}");
        assert!(asked(&rig.wait(MAX_BACKOFF_MS)).is_empty(), "{note}");
    }
}

#[test]
fn a_job_that_is_not_listed_any_more_ends_as_unknown_after_ten_minutes() {
    let mut rig = Rig::with_sidecars();
    rig.list(&[review(1, ReviewState::Running)]);
    rig.answer(eof(&[], "c1"));
    rig.wait(60 * MINUTE);
    rig.send(Input::Sidecars(None));
    rig.list(&[]);
    rig.wait(10 * MINUTE - 1);
    rig.list(&[]);
    assert_eq!(rig.review().unwrap().0, AgentState::Working);
    rig.wait(1);
    rig.list(&[]);
    let unknown = "not listed any more, outcome unknown".to_owned();
    assert_eq!(rig.review(), Some((AgentState::Done, unknown)));
    rig.list(&[review(1, ReviewState::Running)]);
    assert_eq!(rig.review().unwrap().0, AgentState::Working);
}

#[test]
fn lanes_reviews_and_assessments_share_the_places_of_ended_panes() {
    let mut rig = Rig::with_sidecars();
    rig.send(Input::EventsEnded(rig.stream));
    let mut lanes = running(&[1, 2, 3, 4]);
    lanes[3].pr = Some(9);
    rig.send(snapshot(10, lanes));
    let jobs = |state, status| -> Vec<SidecarRow> {
        let reviews = (1..=4).map(|n| review(n, state));
        reviews.chain((1..=4).map(|n| qa(n, status))).collect()
    };
    rig.list(&jobs(ReviewState::Running, AssessmentStatus::Running));
    assert_eq!(rig.panes(), 12);
    let slug = rig.observer.views(rig.now)[&AgentId::review(attempt(1))]
        .slug
        .clone();
    assert_eq!(slug, "app-review-4-2", "the lane of PR #9 has the issue");
    rig.now += 1;
    rig.list(&[review(1, ReviewState::Failed)]);
    for (seq, n) in (11..).zip(1..=4) {
        rig.now += 1;
        rig.event(seq, exited(n, "ask_user", None));
    }
    rig.now += 1;
    let effects = rig.list(&jobs(ReviewState::Failed, AssessmentStatus::Partial));
    assert_eq!(rig.panes(), MAX_RETAINED);
    assert_eq!(rig.review(), None, "the oldest is a review");
    assert_eq!(rig.shown(1), None, "then a lane");
    assert!(rig.shown(2).is_some());
    let history = &rig.observer.ledger().history;
    assert_eq!(history[0].id, AgentId::review(attempt(1)));
    assert_eq!(history[0].message, "review failed");
    assert_eq!(history[0].slug, slug);
    let reads = |effect: &Effect| matches!(effect, Effect::Ask(Query::Transcript { .. }));
    let is_mirror =
        |e: &Effect| reads(e) || matches!(e, Effect::Show(..) | Effect::Unfollow { .. });
    assert!(effects.iter().all(is_mirror), "no notice is acknowledged");
}

#[test]
fn a_restart_keeps_tracked_jobs_and_reads_a_ledger_without_any() {
    let mut rig = Rig::with_sidecars();
    let rows = [
        review(1, ReviewState::Running),
        qa(2, AssessmentStatus::Running),
    ];
    rig.list(&rows);
    rig.list(&[rows[0].clone(), qa(2, AssessmentStatus::Partial)]);
    let before = rig.observer.views(rig.now);
    rig.restart();
    assert_eq!(rig.observer.views(rig.now), before);
    assert!(
        asked(&rig.send(Input::Tick)).is_empty(),
        "the panes open first"
    );
    assert_eq!(asked(&rig.wait(EVERY)), [None, None]);
    let ended = rig.list(&[review(1, ReviewState::Completed)]);
    assert!(asked(&ended).is_empty());
    assert_eq!(rig.panes(), 2);

    let earlier = r#"{"last_applied_seq":7,"entries":{},"history":[]}"#;
    let ledger: Ledger = serde_json::from_str(earlier).unwrap();
    assert_eq!(
        (ledger.last_applied_seq, ledger.sidecars.len()),
        (Some(7), 0)
    );
}
