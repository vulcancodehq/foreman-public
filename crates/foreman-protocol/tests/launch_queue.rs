use foreman_protocol::{
    LaunchQueueCancelParams, LaunchQueueCancelResult, LaunchQueueParams, LaunchQueueResult,
};
use serde_json::json;

#[test]
fn queue_and_cancel_preserve_wire_fields_and_dry_run_defaults() {
    let request = json!({
        "repo": "acme/app", "issue": 8, "blocker": 7,
        "reviewed_running": [3], "reviewed_open_prs": [4, 5],
    });
    let params = serde_json::from_value::<LaunchQueueParams>(request.clone()).unwrap();
    assert!(!params.dry_run);
    assert_eq!(params.blocker, 7);
    let mut expected = request.clone();
    expected["dry_run"] = json!(false);
    assert_eq!(serde_json::to_value(params).unwrap(), expected);
    let mut unknown = request;
    unknown["unexpected"] = json!(true);
    assert!(serde_json::from_value::<LaunchQueueParams>(unknown).is_err());

    let request = json!({"repo": "acme/app", "issue": 8});
    let params = serde_json::from_value::<LaunchQueueCancelParams>(request.clone()).unwrap();
    assert!(!params.dry_run);
    let mut unknown = request;
    unknown["blocker"] = json!(7);
    assert!(serde_json::from_value::<LaunchQueueCancelParams>(unknown).is_err());

    let result = LaunchQueueResult {
        queued: true,
        replaced: false,
        dry_run: true,
        issue: 8,
    };
    assert_eq!(
        serde_json::to_value(result).unwrap(),
        json!({"queued": true, "replaced": false, "dry_run": true, "issue": 8}),
    );
    let result = LaunchQueueCancelResult {
        cancelled: true,
        dry_run: false,
        issue: 8,
    };
    assert_eq!(
        serde_json::to_value(result).unwrap(),
        json!({"cancelled": true, "dry_run": false, "issue": 8}),
    );
}
