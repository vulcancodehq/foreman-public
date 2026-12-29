use foreman_protocol::events::{
    DiffGrowth, OscillationWarning, RecurrenceGranularity, ReviewLoopMetadata,
};
use serde_json::{Value, json};

fn metadata(path: &str) -> ReviewLoopMetadata {
    ReviewLoopMetadata {
        changed_lines: Some(2_849),
        diff_growth: DiffGrowth::between(2_170, 2_849),
        oscillation_warning: Some(OscillationWarning {
            consecutive_heads: 3,
            granularity: Some(RecurrenceGranularity::File),
            finding_ids: vec!["3.1".into()],
            paths: vec![path.into()],
            reason: "blocking findings hit the same file".into(),
        }),
    }
}

#[test]
fn metadata_survives_a_review_body_and_stays_inside_its_comment() {
    assert_eq!(ReviewLoopMetadata::default().marker(), None);
    let sent = metadata("a --> <b>\n.rs");
    let marker = sent.clone().marker().unwrap();
    assert_eq!(marker.matches("-->").count(), 1);
    assert_eq!(marker.lines().count(), 1);
    for end in ["", "\n", "\r\n"] {
        let body = format!("Pair review\r\n\r\n{marker}{end}");
        assert_eq!(ReviewLoopMetadata::parse(&body), Some(sent.clone()));
    }
    for quoted in [format!("{marker}\n\nby Pair"), format!("> {marker}")] {
        assert_eq!(ReviewLoopMetadata::parse(&quoted), None);
    }

    let long = metadata(&"p".repeat(5_000)).marker().unwrap();
    let warning = ReviewLoopMetadata::parse(&long)
        .unwrap()
        .oscillation_warning
        .unwrap();
    assert_eq!(warning.consecutive_heads, 3);
    assert!(warning.paths.is_empty() && warning.finding_ids.is_empty());
}

#[test]
fn metadata_that_the_daemon_could_not_have_written_is_ignored() {
    let parse =
        |json: &Value| ReviewLoopMetadata::parse(&format!("<!-- pair-review-loop:v1 {json} -->"));
    let valid = serde_json::to_value(metadata("src/lib.rs")).unwrap();
    assert!(parse(&valid).is_some());
    let mut without_granularity = valid.clone();
    let warning = without_granularity["oscillation_warning"]
        .as_object_mut()
        .unwrap();
    warning.remove("granularity");
    assert!(parse(&without_granularity).is_some());
    for (pointer, value) in [
        ("/changed_lines", json!(-1)),
        ("/changed_lines", json!(1e30)),
        ("/changed_lines", json!(7)),
        ("/diff_growth/initial_lines", json!(0)),
        ("/diff_growth/delta_lines", json!(1)),
        ("/oscillation_warning/consecutive_heads", json!(1)),
        ("/oscillation_warning/granularity", json!("line")),
        ("/oscillation_warning/reason", json!("r".repeat(5_000))),
    ] {
        let mut forged = valid.clone();
        *forged.pointer_mut(pointer).unwrap() = value;
        assert_eq!(parse(&forged), None, "{pointer}");
    }
    assert_eq!(
        ReviewLoopMetadata::parse("<!-- pair-review-loop:v1 { -->"),
        None
    );
    assert_eq!(ReviewLoopMetadata::parse(""), None);
}
