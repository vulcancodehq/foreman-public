mod config;
mod config_layers;
mod local_helpers;
mod pair_cli_rpc;
mod qa_local;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

use tempfile::TempDir;

fn pair_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_pair"))
}

fn private_tempdir() -> TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn run_pair(args: &[&str], envs: &[(&str, &str)]) -> (i32, String, String) {
    let no_system_layer = private_tempdir();
    let mut cmd = Command::new(pair_bin());
    cmd.args(args);
    cmd.env_remove("PAIR_LAUNCHER_FILE");
    cmd.env(
        "PAIR_TEST_SYSTEM_CONFIG",
        no_system_layer.path().join("config.json"),
    );
    cmd.env(
        "PAIR_TEST_ROLES_FILE",
        no_system_layer.path().join("roles.json"),
    );
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn pair binary");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}
