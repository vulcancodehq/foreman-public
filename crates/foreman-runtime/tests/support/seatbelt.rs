use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use foreman_runtime::{
    RuntimeError, RuntimeResult, SANDBOX_EXEC_BIN_PATH, SandboxPolicy, render_seatbelt_profile,
};
use uuid::Uuid;

fn run_sandbox_sh(
    profile: &str,
    tmpdir: &Path,
    script: &str,
    script_args: &[&OsStr],
) -> RuntimeResult<std::process::Output> {
    let mut cmd = Command::new(SANDBOX_EXEC_BIN_PATH);
    cmd.args(["-p", profile, "--", "/bin/sh", "-c", script, "_"]);
    cmd.args(script_args);
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("TMPDIR", tmpdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|source| RuntimeError::SpawnFailed {
            program: PathBuf::from(SANDBOX_EXEC_BIN_PATH),
            source,
        })
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::thread::{self, JoinHandle};

    use super::*;

    const SOCKET_PROBE_ENV: &str = "FOREMAN_SEATBELT_PROBE_SOCK";

    #[test]
    fn unix_socket_probe_child() {
        let Some(sock) = std::env::var_os(SOCKET_PROBE_ENV) else {
            return;
        };
        let mut stream = UnixStream::connect(&sock).expect("connect to Unix socket under Seatbelt");
        stream.write_all(b"ping").unwrap();
        let mut buf = [0u8; 4];
        stream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"pong");
    }

    struct SocketServerGuard {
        sock_path: PathBuf,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl SocketServerGuard {
        fn start(sock_path: PathBuf) -> Self {
            let listener = UnixListener::bind(&sock_path).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_srv = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                while !stop_srv.load(Ordering::Acquire) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    if stop_srv.load(Ordering::Acquire) {
                        break;
                    }
                    let mut req = [0u8; 4];
                    if stream.read_exact(&mut req).is_ok() && &req == b"ping" {
                        let _ = stream.write_all(b"pong");
                        break;
                    }
                }
            });
            Self {
                sock_path,
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for SocketServerGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = UnixStream::connect(&self.sock_path);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    #[ignore = "requires unsandboxed macOS host (Seatbelt cannot nest)"]
    fn live_sandbox_exec_enforces_write_link_clone_fence_and_allows_unix_sockets_and_dev_null() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("issue-1");
        let sibling = tmp.path().join("issue-2");
        let lane_tmp = tmp.path().join(".tmp-1");
        let run_dir = tmp.path().join("run");
        let denied_dir = tmp.path().join("Desktop");
        for d in [&ws, &sibling, &lane_tmp, &run_dir, &denied_dir] {
            fs::create_dir_all(d).unwrap();
        }
        let denied_file = denied_dir.join("private.txt");
        fs::write(&denied_file, b"denied-data").unwrap();
        let sibling_secret = sibling.join("secret.txt");
        fs::write(&sibling_secret, b"sibling-data").unwrap();
        let own_file = ws.join("own.txt");
        fs::write(&own_file, b"own-data").unwrap();

        let sock_path = run_dir.join("relay.sock");
        let _server = SocketServerGuard::start(sock_path.clone());

        let policy = SandboxPolicy::new(&ws, &lane_tmp)
            .with_deny_read_path(&denied_dir)
            .with_allowed_unix_socket(&run_dir);
        let profile = render_seatbelt_profile(&policy).unwrap();

        let canon_ws = fs::canonicalize(&ws).unwrap();
        let canon_tmp = fs::canonicalize(&lane_tmp).unwrap();
        let canon_sib = fs::canonicalize(&sibling).unwrap();
        let canon_denied = fs::canonicalize(&denied_file).unwrap();
        let canon_secret = fs::canonicalize(&sibling_secret).unwrap();
        let canon_own = fs::canonicalize(&own_file).unwrap();
        let canon_sock = fs::canonicalize(&sock_path).unwrap();

        let ok_ws = run_sandbox_sh(
            &profile,
            &canon_tmp,
            "echo a > \"$1/f.txt\" && test -f \"$1/f.txt\" && rm \"$1/f.txt\" && echo b > \"$2/t.txt\" && rm \"$2/t.txt\"",
            &[canon_ws.as_os_str(), canon_tmp.as_os_str()],
        )
        .unwrap();
        assert!(
            ok_ws.status.success(),
            "allowed writes failed: {}",
            String::from_utf8_lossy(&ok_ws.stderr)
        );

        let sib_target = canon_sib.join("planted.txt");
        let deny_sib = run_sandbox_sh(
            &profile,
            &canon_tmp,
            "echo bad > \"$1\"",
            &[sib_target.as_os_str()],
        )
        .unwrap();
        assert!(!deny_sib.status.success(), "sibling write must fail");
        assert!(!sib_target.exists(), "sibling file must not be created");

        let shared_tmp_target = format!(
            "/tmp/foreman-seatbelt-deny-test-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        );
        let deny_tmp = run_sandbox_sh(
            &profile,
            &canon_tmp,
            "echo bad > \"$1\"",
            &[OsStr::new(&shared_tmp_target)],
        )
        .unwrap();
        assert!(!deny_tmp.status.success(), "shared /tmp write must fail");
        assert!(!Path::new(&shared_tmp_target).exists());

        let escape_hl = canon_ws.join("escape-hl.txt");
        let deny_hl = Command::new(SANDBOX_EXEC_BIN_PATH)
            .args(["-p", &profile, "--", "/bin/ln"])
            .arg(&canon_secret)
            .arg(&escape_hl)
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            !deny_hl.status.success(),
            "cross-workspace hardlink must fail with EPERM"
        );
        assert!(!escape_hl.exists());

        let escape_clone = canon_ws.join("escape-clone.txt");
        let deny_clone = Command::new(SANDBOX_EXEC_BIN_PATH)
            .args(["-p", &profile, "--", "/bin/cp", "-c"])
            .arg(&canon_secret)
            .arg(&escape_clone)
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            !deny_clone.status.success(),
            "cross-workspace APFS clonefile must fail with EPERM"
        );
        assert!(!escape_clone.exists());

        let ok_hl_dst = canon_ws.join("own-hl.txt");
        let ok_hl = Command::new(SANDBOX_EXEC_BIN_PATH)
            .args(["-p", &profile, "--", "/bin/ln"])
            .arg(&canon_own)
            .arg(&ok_hl_dst)
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            ok_hl.status.success(),
            "intra-workspace hardlink failed: {}",
            String::from_utf8_lossy(&ok_hl.stderr)
        );

        let self_exe = std::env::current_exe().unwrap();
        let sock_out = Command::new(SANDBOX_EXEC_BIN_PATH)
            .args(["-p", &profile, "--"])
            .arg(&self_exe)
            .args([
                "--exact",
                "seatbelt::tests::unix_socket_probe_child",
                "--nocapture",
            ])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", &canon_tmp)
            .env(SOCKET_PROBE_ENV, &canon_sock)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert!(
            sock_out.status.success(),
            "Unix socket connect under sandbox failed: stdout={} stderr={}",
            String::from_utf8_lossy(&sock_out.stdout),
            String::from_utf8_lossy(&sock_out.stderr)
        );

        let dev_null = run_sandbox_sh(&profile, &canon_tmp, "echo ok > /dev/null", &[]).unwrap();
        assert!(dev_null.status.success());

        let deny_read = run_sandbox_sh(
            &profile,
            &canon_tmp,
            "cat \"$1\"",
            &[canon_denied.as_os_str()],
        )
        .unwrap();
        assert!(!deny_read.status.success(), "denied read path must fail");
    }
}
