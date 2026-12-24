use std::ops::ControlFlow;
use std::path::Path;

use clap::ValueEnum;
use foreman_ipc::cli::CliError;
use foreman_ipc::privilege::rundir::PRIVATE_LOG_DIR;
use foreman_ipc::{DEFAULT_LOG_DIR, current_euid, resolve_username_uid};
use foreman_protocol::redact::neutralize_controls;
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, SIDECAR_DIRS};
use serde_json::json;

use super::files::{LogAccess, LogPath, tail_offset, visit_lines};
use super::follow::{Cursor, Look, Pace, UntilInterrupted};
use super::{Output, notice, stdout};
use crate::DaemonLogArgs;

const DEFAULT_TAIL: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Daemon {
    Foremand,
    Brokerd,
    Relayd,
    Reviewerd,
    Qad,
    Diagd,
}

impl Daemon {
    fn name(self) -> &'static str {
        match self {
            Self::Foremand => "foremand",
            Self::Brokerd => "brokerd",
            Self::Relayd => "relayd",
            Self::Reviewerd => "reviewerd",
            Self::Qad => "qad",
            Self::Diagd => "diagd",
        }
    }
}

pub(super) fn run(json: bool, args: DaemonLogArgs) -> Result<i32, CliError> {
    let system_dir = if cfg!(target_os = "macos") {
        PRIVATE_LOG_DIR
    } else {
        DEFAULT_LOG_DIR
    };
    let home = std::env::home_dir()
        .ok_or_else(|| CliError::runtime("cannot find the home directory; set HOME"))?;
    let path = log_path(args.daemon, args.err, &home, Path::new(system_dir))?;
    let pace = args.follow.then(UntilInterrupted::start).transpose()?;
    show(
        &path,
        args.tail.unwrap_or(DEFAULT_TAIL),
        json,
        pace,
        stdout(),
    )
}

fn log_path(
    daemon: Daemon,
    err: bool,
    home: &Path,
    system_dir: &Path,
) -> Result<LogPath, CliError> {
    let service = daemon.name();
    let Some(account) = SIDECAR_DIRS.iter().find(|dirs| dirs.log_dir == service) else {
        let stream = if err { "err" } else { "out" };
        return Ok(LogPath {
            dir: home.join("Library/Logs/foreman"),
            name: format!("{service}.{stream}.log"),
            owner: current_euid(),
            access: LogAccess::OwnerWritten,
        });
    };
    let owner = resolve_username_uid(account.user)
        .map_err(|error| CliError::runtime(format!("{service} is not installed: {error}")))?;
    Ok(LogPath {
        dir: system_dir.join(account.log_dir),
        name: format!("{service}{}.log", if err { ".err" } else { "" }),
        owner,
        access: LogAccess::FounderReadable,
    })
}

fn show(
    path: &LogPath,
    tail: usize,
    json: bool,
    pace: Option<impl Pace>,
    mut out: Output<impl std::io::Write>,
) -> Result<i32, CliError> {
    let Some(log) = path.open()? else {
        notice(&format!("{} does not exist", path.display()));
        return Ok(EXIT_FINDINGS);
    };
    let start = tail_offset(&log.file, log.len, tail)
        .map_err(|error| CliError::runtime(format!("cannot read {}: {error}", path.display())))?;
    let text = |bytes: &[u8]| {
        let line = without_colors(&String::from_utf8_lossy(bytes));
        neutralize_controls(&line).into_owned()
    };
    let Some(mut pace) = pace else {
        if json {
            out.write(format!("{{\"path\":{},\"lines\":[", json!(path.display())))?;
        }
        let mut separator = "";
        visit_lines(&log.file, start, log.len, |line| {
            if json {
                out.write(format!("{separator}{}", json!(text(line.bytes))))?;
                separator = ",";
            } else {
                out.line(text(line.bytes))?;
            }
            Ok::<_, CliError>(ControlFlow::Continue(()))
        })?;
        if json {
            out.line("]}")?;
        }
        out.flush()?;
        return Ok(EXIT_OK);
    };
    let mut cursor = Cursor::at(path.clone(), &log, start);
    drop(log);
    loop {
        let look = cursor.read_new(|line| {
            let text = text(line.bytes);
            if json {
                out.line(json!({ "line": text }).to_string())?;
            } else {
                out.line(text)?;
            }
            Ok(ControlFlow::Continue(()))
        })?;
        out.flush()?;
        if look == Look::Missing {
            notice(&format!("{} was removed", path.display()));
            return Ok(EXIT_OK);
        }
        if pace.wait().is_break() {
            return Ok(EXIT_OK);
        }
    }
}

/// Drops the color codes that `foremand` logs with. Other escape sequences stay, to be shown inert.
fn without_colors(line: &str) -> String {
    const ESCAPE: &str = "\u{1b}[";
    let mut plain = String::with_capacity(line.len());
    let mut rest = line;
    while let Some((before, sequence)) = rest.split_once(ESCAPE) {
        plain.push_str(before);
        let codes = sequence.trim_start_matches(|c: char| c.is_ascii_digit() || c == ';');
        rest = codes.strip_prefix('m').unwrap_or_else(|| {
            plain.push_str(ESCAPE);
            sequence
        });
    }
    plain.push_str(rest);
    plain
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use tempfile::TempDir;

    use super::*;

    struct Steps<'a>(Vec<Box<dyn FnMut() + 'a>>);

    impl Pace for Steps<'_> {
        fn wait(&mut self) -> ControlFlow<()> {
            if self.0.is_empty() {
                return ControlFlow::Break(());
            }
            self.0.remove(0)();
            ControlFlow::Continue(())
        }
    }

    fn append(path: &Path, text: &str) {
        let mut content = fs::read(path).unwrap_or_default();
        content.extend_from_slice(text.as_bytes());
        fs::write(path, content).unwrap();
    }

    #[test]
    fn sidecar_logs_belong_to_their_service_account() {
        let home = Path::new("/Users/founder");
        let root = Path::new("/var/log/foreman");
        for (err, name) in [(false, "foremand.out.log"), (true, "foremand.err.log")] {
            let path = log_path(Daemon::Foremand, err, home, root).unwrap();
            assert_eq!(path.dir, home.join("Library/Logs/foreman"));
            assert_eq!((path.name.as_str(), path.owner), (name, current_euid()));
        }
        for daemon in Daemon::value_variants() {
            let known = SIDECAR_DIRS
                .iter()
                .any(|dirs| dirs.log_dir == daemon.name());
            assert_eq!(known, *daemon != Daemon::Foremand);
        }
    }

    #[test]
    fn daemon_lines_are_tailed_followed_and_made_inert() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let path = LogPath {
            dir: dir.clone(),
            name: "foremand.out.log".into(),
            owner: current_euid(),
            access: LogAccess::OwnerWritten,
        };
        let file = dir.join(&path.name);
        fs::write(&file, "old\n\u{1b}[1;31mred\u{1b}[0m \u{1b}[2J\nnew\n").unwrap();
        let shown = |json, pace: Option<Steps<'_>>| {
            let mut out = Vec::new();
            let code = show(&path, 2, json, pace, Output(&mut out)).unwrap();
            (code, String::from_utf8(out).unwrap())
        };
        assert_eq!(
            shown(false, None),
            (EXIT_OK, "red \u{241b}[2J\nnew\n".to_owned())
        );
        let (_, document) = shown(true, None);
        let document: serde_json::Value = serde_json::from_str(&document).unwrap();
        assert_eq!(document["lines"], json!(["red \u{241b}[2J", "new"]));

        let steps = Steps(vec![
            Box::new(|| append(&file, "part")),
            Box::new(|| append(&file, "ial\n")),
            Box::new(|| {
                fs::remove_file(&file).unwrap();
                append(&file, "replaced\n");
            }),
            Box::new(|| fs::remove_file(&file).unwrap()),
            Box::new(|| panic!("followed a removed log")),
        ]);
        let (code, text) = shown(false, Some(steps));
        assert_eq!(code, EXIT_OK);
        assert_eq!(text, "red \u{241b}[2J\nnew\npartial\nreplaced\n");
        assert_eq!(shown(false, None).0, EXIT_FINDINGS);
    }
}
