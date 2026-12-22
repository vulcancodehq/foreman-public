use std::process::Command;

use foreman_host_config::roles::RoleReply;
use foreman_protocol::EXIT_USAGE_OR_ERROR;

#[test]
fn rejects_arguments_with_one_json_reply_and_usage_exit() {
    let output = Command::new(env!("CARGO_BIN_EXE_foreman-roles-helper"))
        .arg("--path")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(EXIT_USAGE_OR_ERROR));
    let RoleReply::Refused { error } = serde_json::from_slice(&output.stdout).unwrap() else {
        panic!("request with arguments was accepted");
    };
    assert!(!error.is_empty());
}
