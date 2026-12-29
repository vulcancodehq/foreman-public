use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::fd::{AsFd, BorrowedFd};

use foreman_ipc::cli::{CliError, emit_result, write_stdout_line};
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    PassStateCommand, lock_trusted_dir, parse_csv_positive_issues, parse_handle,
    publish_private_state, read_private_state,
};
use crate::history::parse_repo;
use crate::upgrade::validate_absolute_path;

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PassState {
    repo: String,
    event_cursor: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    pending_reader: Option<String>,
    in_progress: BTreeSet<u64>,
    tried: BTreeSet<u64>,
    written: BTreeSet<u64>,
}

enum Transition {
    ArmReader { handle: String, cursor: u64 },
    ConsumeReader { handle: String, cursor: u64 },
    Reserve(BTreeSet<u64>),
    Complete { issue: u64, written: bool },
    RefreshPass { open_written: BTreeSet<u64> },
}

pub(super) fn run_pass_state(json_mode: bool, command: PassStateCommand) -> Result<i32, CliError> {
    let (target, transition) = match command {
        PassStateCommand::ArmReader(args) => (
            args.target,
            Transition::ArmReader {
                handle: args.handle,
                cursor: args.cursor,
            },
        ),
        PassStateCommand::ConsumeReader(args) => (
            args.target,
            Transition::ConsumeReader {
                handle: args.handle,
                cursor: args.cursor,
            },
        ),
        PassStateCommand::Reserve(args) => (
            args.target,
            Transition::Reserve(parse_issues(Some(&args.issues), "--issues")?),
        ),
        PassStateCommand::Complete(args) => (
            args.target,
            Transition::Complete {
                issue: args.issue,
                written: args.written,
            },
        ),
        PassStateCommand::RefreshPass(args) => (
            args.target,
            Transition::RefreshPass {
                open_written: parse_issues(
                    args.open_written.as_deref().filter(|raw| !raw.is_empty()),
                    "--open-written",
                )?,
            },
        ),
    };
    let repo = parse_repo(&target.repo)?;
    let path = validate_absolute_path("--state", &target.state)?;
    let unusable =
        |err: &dyn std::fmt::Display| CliError::usage(format!("--state {}: {err}", path.display()));
    let raw = path.as_os_str().as_encoded_bytes();
    let leaf = path.file_name().and_then(OsStr::to_str);
    let leaf = leaf.filter(|leaf| raw.ends_with(leaf.as_bytes()));
    let (Some(parent), Some(leaf)) = (path.parent(), leaf) else {
        return Err(unusable(&"does not name a file"));
    };
    let dir = lock_trusted_dir(parent).map_err(|err| unusable(&err))?;
    let (result, exit) = update_state(dir.as_fd(), leaf, repo, transition)?;
    emit_result(json_mode, &result, || render(&result))?;
    Ok(exit)
}

/// Applies `transition` to `leaf` in `dir`, which the caller has locked.
fn update_state(
    dir: BorrowedFd<'_>,
    leaf: &str,
    repo: String,
    transition: Transition,
) -> Result<(Value, i32), CliError> {
    let mut state = match read_private_state(dir, leaf)? {
        Some(bytes) => PassState::parse(&bytes).map_err(|err| {
            CliError::usage(format!("{leaf} is not a refinement pass state: {err}"))
        })?,
        None => PassState {
            repo: repo.clone(),
            ..PassState::default()
        },
    };
    let outcome = if state.repo == repo {
        state.apply(transition)
    } else {
        Err(format!("the state file belongs to {}", state.repo))
    };
    Ok(match outcome {
        Ok(action) => {
            publish_private_state(dir, leaf, &state)?;
            let mut result = json!(state);
            result["action"] = json!(action);
            (result, EXIT_OK)
        }
        Err(reason) => (
            json!({"action": "refused", "reason": reason}),
            EXIT_FINDINGS,
        ),
    })
}

fn parse_issues(raw: Option<&str>, flag: &str) -> Result<BTreeSet<u64>, CliError> {
    parse_csv_positive_issues(raw, flag).map(BTreeSet::from_iter)
}

fn csv(issues: &BTreeSet<u64>) -> String {
    let issues: Vec<_> = issues.iter().map(u64::to_string).collect();
    issues.join(",")
}

fn render(result: &Value) -> Result<(), CliError> {
    for (field, value) in result.as_object().into_iter().flatten() {
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Array(issues) => {
                let issues: Vec<_> = issues.iter().map(Value::to_string).collect();
                issues.join(",")
            }
            Value::Null => "none".to_owned(),
            other => other.to_string(),
        };
        write_stdout_line(&format!("{field}: {text}"))?;
    }
    Ok(())
}

impl PassState {
    fn parse(bytes: &[u8]) -> Result<Self, String> {
        let state: Self = serde_json::from_slice(bytes).map_err(|err| err.to_string())?;
        if !parse_repo(&state.repo).is_ok_and(|key| key == state.repo) {
            return Err("invalid repo".to_owned());
        }
        if let Some(handle) = &state.pending_reader {
            parse_handle(handle)?;
        }
        if state.tried.contains(&0)
            || !state.in_progress.is_subset(&state.tried)
            || !state.written.is_subset(&state.tried)
            || !state.written.is_disjoint(&state.in_progress)
        {
            return Err("contradictory issue sets".to_owned());
        }
        Ok(state)
    }

    /// Leaves `self` unchanged when it refuses.
    fn apply(&mut self, transition: Transition) -> Result<&'static str, String> {
        match transition {
            Transition::ArmReader { handle, cursor } => {
                if let Some(pending) = &self.pending_reader {
                    return Err(format!("reader {pending} is still pending"));
                }
                self.advance_cursor(cursor)?;
                self.pending_reader = Some(handle);
                Ok("armed")
            }
            Transition::ConsumeReader { handle, cursor } => {
                match &self.pending_reader {
                    Some(pending) if *pending == handle => {}
                    Some(pending) => return Err(format!("the pending reader is {pending}")),
                    None => return Err("no reader is pending".to_owned()),
                }
                self.advance_cursor(cursor)?;
                self.pending_reader = None;
                Ok("consumed")
            }
            Transition::Reserve(issues) => {
                for (held, name) in [
                    (&self.in_progress, "in progress"),
                    (&self.written, "written"),
                ] {
                    let conflicts = &issues & held;
                    if !conflicts.is_empty() {
                        return Err(format!("already {name}: {}", csv(&conflicts)));
                    }
                }
                self.in_progress.extend(&issues);
                self.tried.extend(&issues);
                Ok("reserved")
            }
            Transition::Complete { issue, written } => {
                if !self.in_progress.remove(&issue) {
                    return Err(format!("not in progress: {issue}"));
                }
                if written {
                    self.written.insert(issue);
                }
                Ok("completed")
            }
            Transition::RefreshPass { open_written } => {
                let unknown = &open_written - &self.written;
                if !unknown.is_empty() {
                    return Err(format!("not written in this pass: {}", csv(&unknown)));
                }
                self.tried = &self.in_progress | &open_written;
                self.written = open_written;
                Ok("refreshed")
            }
        }
    }

    fn advance_cursor(&mut self, cursor: u64) -> Result<(), String> {
        if cursor < self.event_cursor {
            return Err(format!(
                "--cursor {cursor} is behind the recorded {}",
                self.event_cursor
            ));
        }
        self.event_cursor = cursor;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_renamed_after_the_lock_keeps_its_pending_reader() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (parent, moved) = (root.join("parent"), root.join("moved"));
        std::fs::create_dir(&parent).unwrap();
        let dir = lock_trusted_dir(&parent).unwrap();
        let arm = |handle: &str, cursor| {
            let handle = handle.to_owned();
            let transition = Transition::ArmReader { handle, cursor };
            update_state(dir.as_fd(), "pass.json", "acme/app".to_owned(), transition).unwrap()
        };
        assert_eq!(arm("r1", 100).1, EXIT_OK);
        let before = std::fs::read(parent.join("pass.json")).unwrap();
        std::fs::rename(&parent, &moved).unwrap();
        let (result, exit) = arm("r2", 0);
        assert_eq!(exit, EXIT_FINDINGS, "{result}");
        assert_eq!(result["action"], "refused");
        assert_eq!(std::fs::read(moved.join("pass.json")).unwrap(), before);
    }
}
