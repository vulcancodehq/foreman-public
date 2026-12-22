//! Shared daemon bootstrap primitives: umask, octal socket mode parsing, OS home lookup,
//! pre-Tokio privilege drop + socket pre-binding, XML-escaped `launchd` plist rendering,
//! and (behind `async-server`) tracing init, signal channels, and common CLI args.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use nix::sys::stat::{Mode, umask};
use nix::unistd::{Uid, User};

use crate::error::IpcError;
use crate::peer::current_euid;
use crate::privilege::{
    BoundUnixSocket, TargetUser, bind_unix_socket_unlistening, drop_privileges_permanently,
    ensure_trusted_runtime_dir,
};

/// Default shared log directory provisioned by root-launched system daemons.
pub const DEFAULT_LOG_DIR: &str = "/var/log/foreman";

/// Default `PATH` for macOS `launchd` daemons that invoke Homebrew/local binaries (`claude`, `codex`, `agy`, `git`, `node`).
pub const DEFAULT_LAUNCHD_PATH: &str = "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin";

/// Restricts the process file creation mask to `0o077` (call while single-threaded before Tokio).
pub fn set_private_umask() {
    umask(Mode::S_IRWXG | Mode::S_IRWXO);
}

/// Parses an octal Unix permission mode in `0o000..=0o777`.
pub fn parse_octal_mode(raw: &str) -> Result<u32, String> {
    u32::from_str_radix(raw, 8)
        .ok()
        .filter(|&m| m <= 0o777)
        .ok_or_else(|| format!("invalid octal --socket-mode {raw:?}"))
}

/// Resolves the effective home directory from explicit override, `--run-as` target home,
/// or the OS passwd database for `geteuid()` (never trusting `HOME` env), falling back to `fallback`.
pub fn effective_home_dir(
    override_home: Option<PathBuf>,
    target_home: Option<PathBuf>,
    fallback: impl Into<PathBuf>,
) -> PathBuf {
    override_home
        .filter(|d| !d.as_os_str().is_empty())
        .or_else(|| target_home.filter(|d| !d.as_os_str().is_empty()))
        .or_else(|| {
            User::from_uid(Uid::from_raw(current_euid()))
                .ok()
                .flatten()
                .map(|u| u.dir)
                .filter(|d| !d.as_os_str().is_empty())
        })
        .unwrap_or_else(|| fallback.into())
}

/// Verifies that a configured socket path matches a socket pre-bound under `--run-as`.
///
/// Fails closed if either path cannot be normalized (e.g. empty or contains `..`).
pub fn verify_prebound_socket_path(
    configured: &Path,
    bound: &BoundUnixSocket,
) -> Result<(), IpcError> {
    let norm_configured = crate::config::normalize_socket_path(configured)?;
    let norm_bound = crate::config::normalize_socket_path(bound.path())?;
    if norm_configured != norm_bound {
        return Err(IpcError::UnsafePath {
            path: configured.to_path_buf(),
            reason: "configured socket path differs from pre-bound --run-as socket; pass explicit socket flag matching config",
        });
    }
    Ok(())
}

/// Result of [`prebind_and_drop_privileges`].
#[derive(Debug)]
pub struct PrebindOutcome {
    pub bound: Vec<BoundUnixSocket>,
    pub target_home: Option<PathBuf>,
}

/// Performs synchronous log-dir provisioning, Unix socket pre-binding, and permanent privilege
/// drop while single-threaded BEFORE creating any Tokio runtime threads.
pub fn prebind_and_drop_privileges(
    run_as: Option<&str>,
    socket_paths: &[PathBuf],
    socket_mode: u32,
    log_dir: &Path,
) -> Result<PrebindOutcome, IpcError> {
    let Some(user_name) = run_as else {
        return Ok(PrebindOutcome {
            bound: Vec::new(),
            target_home: None,
        });
    };
    let target = TargetUser::resolve(user_name)?;
    let target_home = Some(target.home.clone());
    if current_euid() == 0 {
        ensure_trusted_runtime_dir(log_dir, 0o755, None)?;
        let mut prebound = Vec::with_capacity(socket_paths.len());
        for path in socket_paths {
            prebound.push(bind_unix_socket_unlistening(
                path,
                socket_mode,
                Some(&target),
                Some(0o755),
            )?);
        }
        drop_privileges_permanently(&target)?;
        let mut bound = Vec::with_capacity(prebound.len());
        for sock in prebound {
            bound.push(sock.listen(128)?);
        }
        Ok(PrebindOutcome { bound, target_home })
    } else {
        drop_privileges_permanently(&target)?;
        Ok(PrebindOutcome {
            bound: Vec::new(),
            target_home,
        })
    }
}

/// macOS `launchd` `ProcessType` value controlling App Nap, timer coalescing, and CPU QoS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchdProcessType {
    Interactive,
    Standard,
    Background,
}

impl LaunchdProcessType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Interactive => "Interactive",
            Self::Standard => "Standard",
            Self::Background => "Background",
        }
    }
}

/// Controls whether macOS `launchd` starts the job in a new audit session via `SessionCreate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchdSession {
    Inherit,
    Create,
}

/// Parameters for rendering a macOS `launchd` property list XML file.
#[derive(Debug, Clone)]
pub struct LaunchdSpec<'a> {
    pub label: &'a str,
    pub program_args: &'a [&'a str],
    pub process_type: LaunchdProcessType,
    pub session: LaunchdSession,
    pub env: &'a [(&'a str, &'a str)],
    pub stdout_path: &'a str,
    pub stderr_path: &'a str,
}

/// Escapes XML text / element characters (`&`, `<`, `>`, `"`, `'`).
pub fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Renders an XML-escaped macOS `launchd` plist matching Foreman's canonical daemon/agent layout.
pub fn render_launchd_plist(spec: &LaunchdSpec<'_>) -> String {
    let mut out = String::with_capacity(512);
    out.push_str(concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
        "<plist version=\"1.0\">\n",
        "<dict>\n",
    ));
    let _ = writeln!(out, "    <key>Label</key>");
    let _ = writeln!(out, "    <string>{}</string>", xml_escape(spec.label));
    out.push_str("    <key>ProgramArguments</key>\n    <array>\n");
    for arg in spec.program_args {
        let _ = writeln!(out, "        <string>{}</string>", xml_escape(arg));
    }
    out.push_str(concat!(
        "    </array>\n",
        "    <key>RunAtLoad</key>\n",
        "    <true/>\n",
        "    <key>KeepAlive</key>\n",
        "    <true/>\n",
        "    <key>Umask</key>\n",
        "    <integer>63</integer>\n",
        "    <key>ProcessType</key>\n",
    ));
    let _ = writeln!(out, "    <string>{}</string>", spec.process_type.as_str());
    if spec.session == LaunchdSession::Create {
        out.push_str("    <key>SessionCreate</key>\n    <true/>\n");
    }
    if !spec.env.is_empty() {
        out.push_str("    <key>EnvironmentVariables</key>\n    <dict>\n");
        for (k, v) in spec.env {
            let _ = writeln!(out, "        <key>{}</key>", xml_escape(k));
            let _ = writeln!(out, "        <string>{}</string>", xml_escape(v));
        }
        out.push_str("    </dict>\n");
    }
    let _ = writeln!(out, "    <key>StandardOutPath</key>");
    let _ = writeln!(out, "    <string>{}</string>", xml_escape(spec.stdout_path));
    let _ = writeln!(out, "    <key>StandardErrorPath</key>");
    let _ = writeln!(out, "    <string>{}</string>", xml_escape(spec.stderr_path));
    out.push_str("</dict>\n</plist>\n");
    out
}

/// Shared CLI flags flattened into all sidecar daemon binaries.
#[cfg(feature = "async-server")]
#[derive(Debug, clap::Args)]
pub struct DaemonCommonArgs {
    /// Path to the daemon configuration file.
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// Provision runtime dir, bind socket(s) as root, and permanently drop privileges to this user.
    #[arg(long)]
    pub run_as: Option<String>,
    /// Socket file mode in octal (default 0666; authorization is enforced by kernel UID).
    #[arg(long, default_value = "666")]
    pub socket_mode: String,
}

/// Initializes structured tracing with `RUST_LOG` (default `"info"`), optionally in JSON format.
#[cfg(feature = "async-server")]
pub fn init_daemon_tracing(json: bool) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter);
    if json {
        builder.json().init();
    } else {
        builder.init();
    }
}

/// Waits for either `SIGINT` (`Ctrl-C`) or `SIGTERM`.
#[cfg(feature = "async-server")]
pub async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Spawns a background task that flips a `watch::Receiver<bool>` to `true` on `SIGINT` or `SIGTERM`.
#[cfg(feature = "async-server")]
pub fn shutdown_signal_channel() -> tokio::sync::watch::Receiver<bool> {
    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        let _ = tx.send(true);
    });
    rx
}

/// Builds a standard multi-threaded Tokio runtime with all drivers enabled.
#[cfg(feature = "async-server")]
pub fn build_multi_thread_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;

    use super::*;
    use crate::privilege::bind_unix_socket;

    #[test]
    fn parse_octal_mode_and_effective_home_dir_handle_edge_cases() {
        for (raw, expected) in [
            ("0", Some(0o000)),
            ("600", Some(0o600)),
            ("666", Some(0o666)),
            ("777", Some(0o777)),
            ("1000", None),
            ("888", None),
            ("", None),
            ("-1", None),
            ("abc", None),
        ] {
            assert_eq!(parse_octal_mode(raw).ok(), expected, "raw={raw:?}");
        }

        assert_eq!(
            effective_home_dir(
                Some(PathBuf::new()),
                Some(PathBuf::from("/var/lib/target")),
                "/fallback"
            ),
            PathBuf::from("/var/lib/target")
        );
        let resolved = effective_home_dir(Some(PathBuf::new()), Some(PathBuf::new()), "/fallback");
        assert!(!resolved.as_os_str().is_empty());
    }

    #[test]
    fn verify_prebound_socket_path_fails_closed_on_mismatch_and_traversal() {
        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("daemon.sock");
        let bound = bind_unix_socket(&sock, 0o600, None, None).unwrap();

        verify_prebound_socket_path(&sock, &bound).unwrap();
        verify_prebound_socket_path(&tmp.path().join("./daemon.sock"), &bound).unwrap();

        assert!(matches!(
            verify_prebound_socket_path(&tmp.path().join("other.sock"), &bound),
            Err(IpcError::UnsafePath { .. })
        ));
        assert!(matches!(
            verify_prebound_socket_path(&tmp.path().join("../daemon.sock"), &bound),
            Err(IpcError::UnsafePath { .. })
        ));
        assert!(matches!(
            verify_prebound_socket_path(Path::new(""), &bound),
            Err(IpcError::UnsafePath { .. })
        ));
    }

    #[test]
    fn render_launchd_plist_escapes_xml_and_matches_checked_in_plists_byte_for_byte() {
        let escaped = render_launchd_plist(&LaunchdSpec {
            label: "com.test.<a&b>",
            program_args: &["/bin/foo", "--arg=\"'&<>\""],
            process_type: LaunchdProcessType::Background,
            session: LaunchdSession::Inherit,
            env: &[("K&1", "v<1>'\"")],
            stdout_path: "/tmp/out&1.log",
            stderr_path: "/tmp/err<2>.log",
        });
        assert!(escaped.contains("<string>com.test.&lt;a&amp;b&gt;</string>"));
        assert!(escaped.contains("<string>--arg=&quot;&apos;&amp;&lt;&gt;&quot;</string>"));
        assert!(escaped.contains("<key>K&amp;1</key>"));
        assert!(escaped.contains("<string>v&lt;1&gt;&apos;&quot;</string>"));
        assert!(escaped.contains("<string>/tmp/out&amp;1.log</string>"));
        assert!(escaped.contains("<string>/tmp/err&lt;2&gt;.log</string>"));
        assert!(escaped.contains("<key>ProcessType</key>\n    <string>Background</string>"));

        let launchd_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/launchd");
        let cases: &[(&str, LaunchdSpec<'_>)] = &[
            (
                "com.vulcancodehq.foreman.reviewerd.plist",
                LaunchdSpec {
                    label: "com.vulcancodehq.foreman.reviewerd",
                    program_args: &[
                        "/usr/local/bin/foreman-reviewerd",
                        "--config",
                        "/etc/pair/reviewerd.json",
                        "--run-as",
                        "foreman-reviewer",
                        "--socket",
                        "/var/run/foreman/reviewer.sock",
                        "--broker-socket",
                        "/var/run/foreman/broker.sock",
                    ],
                    process_type: LaunchdProcessType::Standard,
                    session: LaunchdSession::Inherit,
                    env: &[("PATH", DEFAULT_LAUNCHD_PATH)],
                    stdout_path: "/var/log/foreman/reviewerd.log",
                    stderr_path: "/var/log/foreman/reviewerd.err.log",
                },
            ),
            (
                "com.vulcancodehq.foreman.qad.plist",
                LaunchdSpec {
                    label: "com.vulcancodehq.foreman.qad",
                    program_args: &[
                        "/usr/local/bin/foreman-qad",
                        "--run-as",
                        "vulcan-qa",
                        "--config",
                        "/etc/pair/qad.json",
                        "--lane-socket",
                        "/var/run/foreman/qa-lane.sock",
                        "--founder-socket",
                        "/var/run/foreman/qa-founder.sock",
                        "--broker-socket",
                        "/var/run/foreman/broker.sock",
                        "--diag-socket",
                        "/var/run/foreman/diag.sock",
                    ],
                    process_type: LaunchdProcessType::Standard,
                    session: LaunchdSession::Inherit,
                    env: &[("PATH", DEFAULT_LAUNCHD_PATH)],
                    stdout_path: "/var/log/foreman/qad.log",
                    stderr_path: "/var/log/foreman/qad.err.log",
                },
            ),
            (
                "com.vulcancodehq.foreman.diagd.plist",
                LaunchdSpec {
                    label: "com.vulcancodehq.foreman.diagd",
                    program_args: &[
                        "/usr/local/bin/foreman-diagd",
                        "--run-as",
                        "foreman-diagnostic",
                        "--socket",
                        "/var/run/foreman/diag.sock",
                    ],
                    process_type: LaunchdProcessType::Standard,
                    session: LaunchdSession::Create,
                    env: &[("PATH", DEFAULT_LAUNCHD_PATH)],
                    stdout_path: "/var/log/foreman/diagd.log",
                    stderr_path: "/var/log/foreman/diagd.err.log",
                },
            ),
            (
                "com.vulcancodehq.foreman.foremand.plist",
                LaunchdSpec {
                    label: "com.vulcancodehq.foreman.foremand",
                    program_args: &["/usr/local/bin/foremand"],
                    process_type: LaunchdProcessType::Interactive,
                    session: LaunchdSession::Inherit,
                    env: &[("PATH", DEFAULT_LAUNCHD_PATH)],
                    stdout_path: "/Users/REPLACE_WITH_USER/Library/Logs/foreman/foremand.out.log",
                    stderr_path: "/Users/REPLACE_WITH_USER/Library/Logs/foreman/foremand.err.log",
                },
            ),
        ];
        for (file, spec) in cases {
            let raw = fs::read_to_string(launchd_dir.join(file)).unwrap();
            let expected = match (raw.find("<!--"), raw.find("-->\n")) {
                (Some(s), Some(e)) => raw.replace(&raw[s..e + 4], ""),
                _ => raw,
            };
            assert_eq!(
                render_launchd_plist(spec),
                expected,
                "plist mismatch for {file}"
            );
            assert!(!expected.contains("<string>Background</string>"), "{file}");
            if *file == "com.vulcancodehq.foreman.diagd.plist" {
                assert!(
                    expected.contains("<key>SessionCreate</key>\n    <true/>"),
                    "{file}"
                );
            } else {
                assert!(!expected.contains("SessionCreate"), "{file}");
            }
        }
        for (name, role, broker) in [
            ("brokerd", "broker", None),
            ("relayd", "relay", Some("/var/run/foreman/broker.sock")),
        ] {
            let label = format!("com.vulcancodehq.foreman.{name}");
            let bin = format!("/usr/local/bin/foreman-{name}");
            let user = format!("foreman-{role}");
            let sock = format!("/var/run/foreman/{role}.sock");
            let mut args = vec![bin.as_str(), "--run-as", &user, "--socket", &sock];
            if let Some(b) = broker {
                args.extend(["--broker-socket", b]);
            }
            let spec = LaunchdSpec {
                label: &label,
                program_args: &args,
                process_type: LaunchdProcessType::Standard,
                session: LaunchdSession::Inherit,
                env: &[],
                stdout_path: &format!("/var/log/foreman/{name}.log"),
                stderr_path: &format!("/var/log/foreman/{name}.err.log"),
            };
            let want = fs::read_to_string(launchd_dir.join(format!("{label}.plist"))).unwrap();
            assert_eq!(render_launchd_plist(&spec), want, "{label}");
            assert!(!want.contains("SessionCreate"), "{label}");
        }
    }
}
