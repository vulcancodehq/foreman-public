use std::process::Command;

use foreman_protocol::EXIT_USAGE_OR_ERROR;

#[test]
fn refuses_directories_outside_the_system_paths_without_creating_them() {
    let tmp = tempfile::tempdir().unwrap();
    let run_dir = tmp.path().join("run");
    let log_dir = tmp.path().join("log");
    let output = Command::new(env!("CARGO_BIN_EXE_foreman-rundir-helper"))
        .arg("--run-dir")
        .arg(&run_dir)
        .arg("--log-dir")
        .arg(&log_dir)
        .arg("--lane-dir")
        .arg(run_dir.join("lane"))
        .args(["--uid", "501", "--gid", "20"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(EXIT_USAGE_OR_ERROR));
    assert!(!output.stderr.is_empty());
    assert!(!run_dir.exists() && !log_dir.exists());
}
