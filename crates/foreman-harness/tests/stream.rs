use foreman_harness::ThreadIdStreamScanner;
use foreman_protocol::HarnessKind;
use foreman_protocol::OutputStream::{Stderr, Stdout};
use foreman_protocol::observability::StreamMetrics;
use serde_json::{Value, json};

#[test]
fn a_loss_reported_with_stderr_restarts_the_stdout_scan_at_its_next_line() {
    const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"s-1"}"#;
    let (head, tail) = INIT.split_at(20);

    let mut scanner = ThreadIdStreamScanner::new(None);
    scanner.push_chunk(Stdout, head.as_bytes(), false);
    scanner.push_chunk(Stderr, b"warning\n", true);
    assert_eq!(
        scanner.push_chunk(Stdout, format!("{tail}\n").as_bytes(), false),
        None
    );
    let next = format!("{INIT}\n");
    assert_eq!(
        scanner.push_chunk(Stdout, next.as_bytes(), false),
        Some("s-1")
    );

    let mut scanner = ThreadIdStreamScanner::new(None);
    scanner.push_chunk(Stdout, INIT.as_bytes(), false);
    scanner.push_chunk(Stderr, b"warning\n", true);
    assert_eq!(scanner.finish(), None);

    let mut scanner = ThreadIdStreamScanner::new(None);
    scanner.push_chunk(Stdout, INIT.as_bytes(), false);
    scanner.push_chunk(Stderr, b"warning\n", false);
    assert_eq!(scanner.finish(), Some("s-1"));
}

fn metrics(harness: HarnessKind, lines: &[Value]) -> StreamMetrics {
    let mut scanner = ThreadIdStreamScanner::new(Some(harness));
    for line in lines {
        scanner.push_chunk(Stdout, format!("{line}\n").as_bytes(), false);
    }
    scanner.finish();
    scanner.metrics()
}

fn measured(
    peak: Option<u64>,
    compactions: Option<u64>,
    [uncached, cached, creation, output]: [Option<u64>; 4],
) -> StreamMetrics {
    StreamMetrics {
        peak_input_tokens: peak,
        context_window_tokens: None,
        compaction_count: compactions,
        uncached_input_tokens: uncached,
        cached_input_tokens: cached,
        cache_creation_input_tokens: creation,
        output_tokens: output,
    }
}

const UNBILLED: [Option<u64>; 4] = [None; 4];

fn claude_init() -> Value {
    json!({"type": "system", "subtype": "init", "session_id": "s-1", "model": "opus"})
}

fn claude_usage([input, creation, read, output]: [u64; 4]) -> Value {
    json!({
        "input_tokens": input, "cache_creation_input_tokens": creation,
        "cache_read_input_tokens": read, "output_tokens": output,
    })
}

fn claude_call(id: &str, input: [u64; 3]) -> Value {
    let [uncached, creation, read] = input;
    json!({
        "type": "assistant", "parent_tool_use_id": null,
        "message": {"id": id, "usage": claude_usage([uncached, creation, read, 1])},
    })
}

fn claude_result(usage: [u64; 4]) -> Value {
    json!({"type": "result", "session_id": "s-1", "usage": claude_usage(usage)})
}

#[test]
fn claude_counts_each_call_and_total_once() {
    let mut subagent = claude_call("sub", [9_000, 0, 0]);
    subagent["parent_tool_use_id"] = json!("toolu_1");
    let mut negative = claude_call("bad", [0; 3]);
    negative["message"]["usage"]["input_tokens"] = json!(-1);
    let huge = claude_call("huge", [i64::MAX as u64, 1, 0]);
    let partial = json!({
        "type": "stream_event",
        "event": {"type": "message_start", "message": claude_call("m1", [10, 20, 30])["message"]},
    });
    let compacted = json!({"type": "system", "subtype": "compact_boundary"});
    let first = || claude_call("m1", [10, 20, 30]);
    let second = || claude_call("m2", [1, 2, 40]);
    let total = [Some(11), Some(70), Some(22), Some(500)];
    let result = || claude_result([11, 22, 70, 500]);
    for (name, lines, expected) in [
        (
            "repeated message, subagent and result",
            vec![
                claude_init(),
                partial,
                first(),
                first(),
                subagent,
                second(),
                result(),
            ],
            measured(Some(60), Some(0), total),
        ),
        (
            "killed before the result, whose output count is unknown",
            vec![claude_init(), first(), first(), second()],
            measured(Some(60), Some(0), [Some(11), Some(70), Some(22), None]),
        ),
        (
            "one result for each turn",
            vec![
                claude_init(),
                first(),
                result(),
                claude_init(),
                second(),
                result(),
            ],
            measured(Some(60), Some(0), total.map(|tokens| tokens.map(|n| n * 2))),
        ),
        (
            "a zeroed result after a crash",
            vec![claude_init(), first(), claude_result([0; 4])],
            measured(Some(60), Some(0), [Some(10), Some(30), Some(20), None]),
        ),
        (
            "compaction",
            vec![
                claude_init(),
                first(),
                compacted.clone(),
                compacted,
                result(),
            ],
            measured(Some(60), Some(2), total),
        ),
        (
            "an invalid count, covered by the result",
            vec![claude_init(), first(), negative.clone(), result()],
            measured(None, None, total),
        ),
        (
            "an invalid count without a result",
            vec![claude_init(), first(), negative],
            measured(None, None, UNBILLED),
        ),
        (
            "counts too large to store",
            vec![claude_init(), first(), huge],
            measured(None, None, UNBILLED),
        ),
        (
            "a login failure",
            vec![claude_init(), claude_result([0; 4])],
            measured(None, Some(0), UNBILLED),
        ),
        ("no events", vec![], measured(None, None, UNBILLED)),
    ] {
        assert_eq!(metrics(HarnessKind::Claude, &lines), expected, "{name}");
    }
}

#[test]
fn claude_reports_the_window_of_its_main_model() {
    let window = |size: u64| json!({"contextWindow": size});
    for (models, expected) in [
        (
            json!({"opus": window(200_000), "haiku": window(100_000)}),
            Some(200_000),
        ),
        (json!({"opus-dated": window(200_000)}), Some(200_000)),
        (json!({"sonnet": window(1), "haiku": window(2)}), None),
        (json!({"opus": {"contextWindow": -5}}), None),
        (json!(null), None),
    ] {
        let mut result = claude_result([1; 4]);
        result["modelUsage"] = models.clone();
        let metrics = metrics(HarnessKind::Claude, &[claude_init(), result]);
        assert_eq!(metrics.context_window_tokens, expected, "{models}");
    }
}

#[test]
fn codex_bills_turns_and_never_reports_their_sum_as_occupancy() {
    let started = || json!({"type": "turn.started"});
    let completed = |input: i64, cached: i64| {
        json!({"type": "turn.completed", "usage": {
            "input_tokens": input, "cached_input_tokens": cached, "output_tokens": 7,
        }})
    };
    for (name, lines, expected) in [
        (
            "two turns",
            vec![started(), completed(100, 60), started(), completed(50, 50)],
            measured(None, None, [Some(40), Some(110), None, Some(14)]),
        ),
        (
            "a killed second turn",
            vec![started(), completed(100, 60), started()],
            measured(None, None, UNBILLED),
        ),
        (
            "an invalid turn",
            vec![started(), completed(-1, 0), started(), completed(5, 0)],
            measured(None, None, UNBILLED),
        ),
        (
            "a failed turn, although a later one completes",
            vec![
                started(),
                json!({"type": "turn.failed"}),
                started(),
                completed(100, 60),
            ],
            measured(None, None, UNBILLED),
        ),
        (
            "a turn without an end before one that completes",
            vec![started(), started(), completed(100, 60)],
            measured(None, None, UNBILLED),
        ),
        (
            "more cached than input tokens",
            vec![started(), completed(10, 11)],
            measured(None, None, UNBILLED),
        ),
        (
            "an observed compaction",
            vec![
                started(),
                json!({"type": "context_compacted"}),
                completed(9, 0),
            ],
            measured(None, Some(1), [Some(9), Some(0), None, Some(7)]),
        ),
    ] {
        assert_eq!(metrics(HarnessKind::Codex, &lines), expected, "{name}");
    }
}

fn agy_usage(input: u64, cached: u64) -> Value {
    json!({
        "input_tokens": input, "output_tokens": 4, "thinking_tokens": 0,
        "cache_read_tokens": cached, "total_tokens": input + 4,
    })
}

#[test]
fn antigravity_results_replace_each_other_and_steps_show_occupancy() {
    let step = |kind: &str, input, cached| {
        json!({"event": "step_update", "step_update": {
            "state": "DONE", "step_type": kind, "usage": agy_usage(input, cached),
        }})
    };
    let result =
        |input, cached| json!({"event": "result", "result": {"usage": agy_usage(input, cached)}});
    let mut lines = vec![
        json!({"event": "init", "conversation_id": "c-1"}),
        step("agent_response", 30_384, 0),
        result(30_384, 0),
        step("checkpoint", 90_000, 0),
        step("agent_response", 278, 30_214),
        result(30_662, 30_214),
    ];
    let billed = [Some(30_662), Some(30_214), None, Some(4)];
    assert_eq!(
        metrics(HarnessKind::Agy, &lines),
        measured(Some(30_492), None, billed)
    );
    lines.push(step("agent_response", 5, 0));
    assert_eq!(
        metrics(HarnessKind::Agy, &lines),
        measured(Some(30_492), None, UNBILLED)
    );
}

#[test]
fn a_resumed_thread_is_not_billed_for_its_earlier_use() {
    let codex = [
        json!({"type": "thread.started", "thread_id": "t-1"}),
        json!({"type": "turn.completed", "usage": {"input_tokens": 9, "output_tokens": 1}}),
    ];
    let agy = [
        json!({"event": "init", "conversation_id": "t-1"}),
        json!({"event": "result", "result": {"usage": agy_usage(9, 0)}}),
    ];
    let claude = [
        json!({"type": "system", "subtype": "init", "session_id": "t-1"}),
        claude_result([9, 0, 0, 1]),
    ];
    for (harness, lines, on_resume) in [
        (HarnessKind::Codex, codex, None),
        (HarnessKind::Agy, agy, None),
        (HarnessKind::Claude, claude, Some(9)),
    ] {
        for (previous, skip, expected) in [
            (None, 0, Some(9)),
            (Some("t-0"), 0, Some(9)),
            (Some("t-1"), 0, on_resume),
            (Some("t-1"), 1, on_resume),
        ] {
            let mut scanner =
                ThreadIdStreamScanner::new(Some(harness)).after_thread(previous.map(str::to_owned));
            for line in &lines[skip..] {
                scanner.push_chunk(Stdout, format!("{line}\n").as_bytes(), false);
            }
            let billed = scanner.metrics().uncached_input_tokens;
            assert_eq!(billed, expected, "{harness:?} {previous:?} {skip}");
        }
    }
}

#[test]
fn lost_output_hides_what_it_may_have_changed() {
    let init = format!("{}\n", claude_init());
    let call = format!("{}\n", claude_call("m1", [10, 20, 30]));
    let result = format!("{}\n", claude_result([11, 22, 70, 500]));
    let (head, tail) = call.split_at(40);
    let padding = "x".repeat(300 * 1024);
    let oversized = format!("{{\"type\":\"assistant\",\"text\":\"{padding}\"}}\n");
    let oversized_tool_output = format!("{{\"type\":\"user\",\"text\":\"{padding}\"}}\n");
    let total = [Some(11), Some(70), Some(22), Some(500)];
    let whole = measured(Some(60), Some(0), total);
    let lost = measured(None, None, UNBILLED);
    for (name, middle, expected) in [
        (
            "split line",
            vec![(Stdout, head, false), (Stdout, tail, false)],
            whole,
        ),
        (
            "cut line",
            vec![(Stdout, head, false), (Stdout, tail, true)],
            lost,
        ),
        (
            "loss reported with stderr",
            vec![
                (Stdout, head, false),
                (Stderr, "w\n", true),
                (Stdout, tail, false),
            ],
            lost,
        ),
        (
            "malformed line",
            vec![(Stdout, &call, false), (Stdout, "{\"type\":\n", false)],
            lost,
        ),
        (
            "plain text",
            vec![(Stdout, &call, false), (Stdout, "note\n", false)],
            whole,
        ),
        (
            "oversized event",
            vec![(Stdout, &call, false), (Stdout, &oversized, false)],
            lost,
        ),
        (
            "oversized tool output",
            vec![
                (Stdout, &call, false),
                (Stdout, &oversized_tool_output, false),
            ],
            whole,
        ),
    ] {
        let mut scanner = ThreadIdStreamScanner::new(Some(HarnessKind::Claude));
        assert_eq!(
            scanner.push_chunk(Stdout, init.as_bytes(), false),
            Some("s-1")
        );
        for (stream, text, truncated) in middle {
            assert_eq!(scanner.push_chunk(stream, text.as_bytes(), truncated), None);
        }
        assert_eq!(
            scanner.push_chunk(Stdout, result.trim_end().as_bytes(), false),
            None
        );
        assert_eq!(scanner.finish(), None, "{name}");
        assert_eq!(scanner.metrics(), expected, "{name}");
    }

    let mut unknown = ThreadIdStreamScanner::new(None);
    unknown.push_chunk(Stdout, format!("{init}{call}{result}").as_bytes(), false);
    assert_eq!(unknown.captured(), Some("s-1"));
    assert_eq!(unknown.metrics(), StreamMetrics::default());
}

#[test]
fn a_turn_total_does_not_cover_a_turn_that_lost_output_may_hide() {
    enum Step {
        Line(Value),
        Raw(String),
        Loss,
    }
    use Step::{Line, Loss, Raw};
    let codex = || {
        Line(json!({"type": "turn.completed", "usage": {
            "input_tokens": 9, "cached_input_tokens": 0, "output_tokens": 1,
        }}))
    };
    let started = || Line(json!({"type": "turn.started"}));
    let init = || Line(claude_init());
    let call = |id: &str| Line(claude_call(id, [9, 0, 0]));
    let result = || Line(claude_result([9, 0, 0, 1]));
    let agy = || Line(json!({"event": "result", "result": {"usage": agy_usage(9, 0)}}));
    let malformed = || Raw("{\"type\":\n".to_owned());
    let oversized = || {
        Raw(format!(
            "{{\"type\":\"x\",\"text\":\"{}\"}}\n",
            "x".repeat(300 * 1024)
        ))
    };
    let (claude_kind, codex_kind) = (HarnessKind::Claude, HarnessKind::Codex);
    for (name, harness, steps, billed) in [
        (
            "Codex, between turns",
            codex_kind,
            vec![started(), codex(), Loss, codex()],
            None,
        ),
        (
            "Codex, in its first turn",
            codex_kind,
            vec![started(), Loss, codex()],
            None,
        ),
        (
            "Codex, malformed",
            codex_kind,
            vec![started(), malformed(), codex()],
            None,
        ),
        (
            "Codex, oversized",
            codex_kind,
            vec![started(), oversized(), codex()],
            None,
        ),
        (
            "Claude, first result lost",
            claude_kind,
            vec![init(), call("a"), Loss, init(), call("b"), result()],
            None,
        ),
        (
            "Claude, after a settled turn",
            claude_kind,
            vec![init(), result(), init(), Loss, result()],
            None,
        ),
        (
            "Claude, a turn without a result",
            claude_kind,
            vec![init(), call("a"), init(), call("b"), result()],
            None,
        ),
        (
            "Claude, in its only turn",
            claude_kind,
            vec![init(), call("a"), Loss, result()],
            None,
        ),
        (
            "Claude, after its result",
            claude_kind,
            vec![init(), result(), Loss],
            None,
        ),
        (
            "Antigravity, recovered",
            HarnessKind::Agy,
            vec![agy(), Loss, agy()],
            Some(9),
        ),
        (
            "Antigravity, at the end",
            HarnessKind::Agy,
            vec![agy(), Loss],
            None,
        ),
    ] {
        let mut scanner = ThreadIdStreamScanner::new(Some(harness));
        for step in steps {
            match step {
                Line(event) => scanner.push_chunk(Stdout, format!("{event}\n").as_bytes(), false),
                Raw(text) => scanner.push_chunk(Stdout, text.as_bytes(), false),
                Loss => scanner.push_chunk(Stderr, b"\n", true),
            };
            scanner.push_chunk(Stdout, b"\n", false);
        }
        scanner.finish();
        let metrics = scanner.metrics();
        assert_eq!(metrics.uncached_input_tokens, billed, "{name}");
        assert_eq!(metrics.output_tokens.is_some(), billed.is_some(), "{name}");
    }
}

#[test]
fn claude_counts_scattered_repeats_once_up_to_a_bounded_number_of_calls() {
    let a = || claude_call("a", [10, 0, 0]);
    let b = || claude_call("b", [20, 0, 0]);
    let scattered = metrics(HarnessKind::Claude, &[claude_init(), a(), b(), a()]);
    assert_eq!(scattered.uncached_input_tokens, Some(30));

    let next_turn = [
        claude_init(),
        a(),
        claude_result([10, 0, 0, 1]),
        claude_init(),
        a(),
    ];
    let next_turn = metrics(HarnessKind::Claude, &next_turn);
    assert_eq!(next_turn.uncached_input_tokens, Some(20));

    let long_id = claude_call(&"x".repeat(200), [7, 0, 0]);
    let long_id = metrics(HarnessKind::Claude, &[claude_init(), long_id]);
    assert_eq!(long_id, measured(Some(7), Some(0), UNBILLED));

    let mut lines = vec![claude_init()];
    lines.extend((0..4096).map(|n| claude_call(&format!("m{n}"), [1, 0, 0])));
    let full = metrics(HarnessKind::Claude, &lines);
    assert_eq!(full.uncached_input_tokens, Some(4096));
    lines.push(claude_call("m0", [1, 0, 0]));
    assert_eq!(metrics(HarnessKind::Claude, &lines), full);
    lines.push(claude_call("one more", [5, 0, 0]));
    let beyond = metrics(HarnessKind::Claude, &lines);
    assert_eq!(beyond, measured(Some(5), Some(0), UNBILLED));
    lines.push(claude_result([4101, 0, 0, 3]));
    let covered = metrics(HarnessKind::Claude, &lines);
    let total = [Some(4101), Some(0), Some(0), Some(3)];
    assert_eq!(covered, measured(Some(5), Some(0), total));
}

#[test]
fn a_claude_result_does_not_cover_an_init_discarded_after_a_loss() {
    let mut scanner = ThreadIdStreamScanner::new(Some(HarnessKind::Claude));
    let mut push = |stream, text: String, truncated| {
        scanner.push_chunk(stream, text.as_bytes(), truncated);
    };
    push(Stdout, format!("{}\n", claude_init()), false);
    push(
        Stdout,
        format!("{}\n", claude_call("a", [100, 0, 0])),
        false,
    );
    push(Stderr, "warning\n".to_owned(), true);
    push(Stdout, format!("{}\n", claude_init()), false);
    push(Stdout, format!("{}\n", claude_result([9, 0, 0, 1])), false);
    assert_eq!(scanner.metrics(), measured(None, None, UNBILLED));
}
