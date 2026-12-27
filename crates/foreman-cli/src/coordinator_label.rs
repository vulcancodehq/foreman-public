//! Marks the `hc` terminal of a coordinator, so that `foreman-pane-bridge` nests panes under it.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use foreman_ipc::cmd::run_command_bounded;
use foreman_ipc::non_empty_abs_dir;
use foreman_protocol::RepoSlug;

const TIMEOUT: Duration = Duration::from_secs(2);
const MAX_OUTPUT_BYTES: usize = 4096;

/// Labels the `hc` terminal that this process runs in, if any. Every failure is ignored, because
/// the label only decides where panes are shown.
pub(crate) fn label_this_terminal(repo: &str) {
    let Ok(terminal_id) = env::var("HC_TERMINAL_ID") else {
        return;
    };
    if !is_bare_terminal_id(&terminal_id) {
        return;
    }
    if let Some(hc_bin) = installed_hc() {
        label_terminal(&hc_bin, &terminal_id, repo);
    }
}

/// Never looks in `PATH`, like `foreman-pane-bridge`.
fn installed_hc() -> Option<PathBuf> {
    let local = non_empty_abs_dir(env::var_os("HOME").as_deref()).map(|h| h.join(".local/bin"));
    let fixed = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(PathBuf::from);
    local
        .into_iter()
        .chain(fixed)
        .map(|dir| dir.join("hc"))
        .find(|path| path.is_file())
}

fn is_bare_terminal_id(text: &str) -> bool {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-');
    !text.is_empty() && text.len() <= 128 && !text.starts_with('-') && text.bytes().all(allowed)
}

fn label_terminal(hc_bin: &Path, terminal_id: &str, repo: &str) {
    let Ok(repo) = RepoSlug::parse(repo) else {
        return;
    };
    if !is_bare_terminal_id(terminal_id) {
        return;
    }
    let label = format!("foreman_coordinator={}", repo.canonical_key());
    let mut command = Command::new(hc_bin);
    command.args(["label", terminal_id, &label]);
    let _ = run_command_bounded(&mut command, TIMEOUT, MAX_OUTPUT_BYTES);
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    #[test]
    fn labels_only_a_bare_terminal_and_survives_every_failure() {
        let dir = tempfile::tempdir().unwrap();
        let hc = dir.path().join("hc");
        let calls = dir.path().join("calls");
        for (terminal_id, repo, exit, expected) in [
            (
                "t2b2",
                "Acme/App",
                0,
                "label t2b2 foreman_coordinator=acme/app\n",
            ),
            (
                "t_1-b",
                "acme/app",
                3,
                "label t_1-b foreman_coordinator=acme/app\n",
            ),
            ("t2b2", "acme", 0, ""),
            ("t2b2", "acme/app x", 0, ""),
            ("", "acme/app", 0, ""),
            ("-x", "acme/app", 0, ""),
            ("--json", "acme/app", 0, ""),
            ("ovh-vps4/t1", "acme/app", 0, ""),
            ("a b", "acme/app", 0, ""),
            (&"t".repeat(129), "acme/app", 0, ""),
        ] {
            let script = format!(
                "#!/bin/sh\necho \"$*\" >>\"${{0%/*}}/calls\"\necho noise\necho noise >&2\nexit {exit}\n"
            );
            fs::write(&hc, script).unwrap();
            fs::set_permissions(&hc, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(&calls, "").unwrap();
            label_terminal(&hc, terminal_id, repo);
            let called = fs::read_to_string(&calls).unwrap();
            assert_eq!(called, expected, "{terminal_id:?} {repo:?}");
        }
        label_terminal(&dir.path().join("missing"), "t2b2", "acme/app");
    }
}
