//! macOS `launchd` LaunchAgent plist renderer with explicit absolute UTF-8 paths (zero `~` expansion).

use std::path::{Component, Path};

use foreman_ipc::{
    DEFAULT_LAUNCHD_PATH, LaunchdProcessType, LaunchdSession, LaunchdSpec, ensure_private_dir,
    render_launchd_plist,
};

use crate::config::map_ipc_dir_err;
use crate::error::{ForemandError, ForemandResult};

pub const DEFAULT_FOREMAND_BIN: &str = "/usr/local/bin/foremand";

/// Validates absolute UTF-8 paths (rejecting `~`, relative paths, `..`, and control chars),
/// optionally creates `<home>/Library/Logs/foreman` (`0700`, rejecting symlinks), and renders
/// a valid macOS LaunchAgent XML plist for `com.vulcancodehq.foreman.foremand`.
pub fn render_launchagent_plist(
    home_dir: &Path,
    bin_path: &Path,
    create_log_dir: bool,
) -> ForemandResult<String> {
    render_launchagent_plist_with_config(home_dir, bin_path, None, create_log_dir)
}

/// Renders a macOS LaunchAgent XML plist with an optional explicit `--config <PATH>` argument.
pub fn render_launchagent_plist_with_config(
    home_dir: &Path,
    bin_path: &Path,
    config_path: Option<&Path>,
    create_log_dir: bool,
) -> ForemandResult<String> {
    validate_abs_clean_utf8("home", home_dir)?;
    let bin_str = validate_abs_clean_utf8("bin", bin_path)?;
    let config_str = config_path
        .map(|p| validate_abs_clean_utf8("config", p))
        .transpose()?;

    let log_dir = home_dir.join("Library/Logs/foreman");
    if create_log_dir {
        ensure_private_dir(&log_dir).map_err(|e| map_ipc_dir_err(e, "log"))?;
    }
    let out_path = log_dir.join("foremand.out.log");
    let err_path = log_dir.join("foremand.err.log");
    let out_str = out_path
        .to_str()
        .ok_or_else(|| ForemandError::InvalidConfig {
            reason: "stdout log path is not valid UTF-8".to_owned(),
        })?;
    let err_str = err_path
        .to_str()
        .ok_or_else(|| ForemandError::InvalidConfig {
            reason: "stderr log path is not valid UTF-8".to_owned(),
        })?;

    let mut program_args = vec![bin_str];
    if let Some(cfg) = config_str {
        program_args.push("--config");
        program_args.push(cfg);
    }
    Ok(render_launchd_plist(&LaunchdSpec {
        label: "com.vulcancodehq.foreman.foremand",
        user_name: None,
        throttle_interval: None,
        program_args: &program_args,
        process_type: LaunchdProcessType::Interactive,
        session: LaunchdSession::Create,
        env: &[("PATH", DEFAULT_LAUNCHD_PATH)],
        stdout_path: out_str,
        stderr_path: err_str,
    }))
}

fn validate_abs_clean_utf8<'a>(label: &str, path: &'a Path) -> ForemandResult<&'a str> {
    let raw = path.to_str().ok_or_else(|| ForemandError::InvalidConfig {
        reason: format!("{label} path must be valid UTF-8"),
    })?;
    let bad = raw.is_empty()
        || !path.is_absolute()
        || raw.contains('~')
        || raw.chars().any(char::is_control)
        || path.components().any(|c| matches!(c, Component::ParentDir));
    if bad {
        return Err(ForemandError::InvalidConfig {
            reason: format!(
                "{label} path must be clean absolute without '~', '..', or control chars"
            ),
        });
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn renders_valid_launchagent_escapes_xml_and_rejects_bad_paths() {
        let dir = TempDir::new().unwrap();
        let plist =
            render_launchagent_plist(dir.path(), Path::new(DEFAULT_FOREMAND_BIN), true).unwrap();
        assert!(!plist.contains('~'));
        assert!(plist.contains("com.vulcancodehq.foreman.foremand"));
        assert!(plist.contains("<key>ProcessType</key>\n    <string>Interactive</string>"));
        assert!(plist.contains("<key>SessionCreate</key>\n    <true/>"));
        let log_dir = dir.path().join("Library/Logs/foreman");
        assert_eq!(
            fs::symlink_metadata(&log_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let escaped = render_launchagent_plist(
            Path::new(r#"/Users/a&b<c>d"e'f"#),
            Path::new("/opt/bin/foremand"),
            false,
        )
        .unwrap();
        assert!(escaped.contains(
            "/Users/a&amp;b&lt;c&gt;d&quot;e&apos;f/Library/Logs/foreman/foremand.out.log"
        ));

        let non_utf8 = Path::new(OsStr::from_bytes(b"/Users/bad\xffpath"));
        assert!(
            render_launchagent_plist(non_utf8, Path::new(DEFAULT_FOREMAND_BIN), false).is_err()
        );
        for bad in ["~/home", "relative/home", "/tmp/../etc"] {
            assert!(
                render_launchagent_plist(Path::new(bad), Path::new(DEFAULT_FOREMAND_BIN), false)
                    .is_err()
            );
        }

        let with_cfg = render_launchagent_plist_with_config(
            dir.path(),
            Path::new(DEFAULT_FOREMAND_BIN),
            Some(Path::new("/etc/foreman/foremand.yaml")),
            false,
        )
        .unwrap();
        assert!(with_cfg.contains("<string>--config</string>"));
        assert!(with_cfg.contains("<string>/etc/foreman/foremand.yaml</string>"));
        assert!(
            render_launchagent_plist_with_config(
                dir.path(),
                Path::new(DEFAULT_FOREMAND_BIN),
                Some(Path::new("relative.yaml")),
                false,
            )
            .is_err()
        );
    }
}
