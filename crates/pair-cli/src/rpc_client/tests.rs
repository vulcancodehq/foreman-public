use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixListener;

use foreman_ipc::{read_json_frame_sync, write_json_frame_sync};
use foreman_protocol::{RpcRequest, RpcResponse};

use super::*;

#[test]
fn socket_path_resolution_and_frame_caps() {
    let overrides = [
        ("PAIR_QA_SOCKET", "/shared.sock"),
        ("PAIR_QA_LANE_SOCKET", " "),
        ("PAIR_REVIEWER_SOCKET", "/review.sock"),
        ("FOREMAN_DAEMON_SOCKET", "/unsupported.sock"),
    ];
    let env = |name: &str| {
        overrides
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| OsString::from(*v))
    };
    let rows = [
        (
            SocketKind::Reviewer,
            Some("/explicit.sock"),
            false,
            "/explicit.sock",
        ),
        (SocketKind::Reviewer, None, false, "/review.sock"),
        (SocketKind::QaLane, None, false, "/shared.sock"),
        (SocketKind::QaFounder, None, false, QA_FOUNDER_SOCKET),
        (SocketKind::Relay, None, false, RELAY_SOCKET),
        (SocketKind::Foremand, None, true, FOREMAND_LANE_SOCKET_PATH),
    ];
    for (kind, explicit, has_lane_cap, expected) in rows {
        assert_eq!(
            resolve_socket_path(kind, explicit.map(Path::new), has_lane_cap, env).unwrap(),
            Path::new(expected)
        );
    }
    assert_eq!(
        SocketKind::QaLane.max_frame_bytes(),
        MAX_ARTIFACT_FRAME_BYTES
    );
    assert_eq!(
        SocketKind::QaFounder.max_frame_bytes(),
        MAX_ARTIFACT_FRAME_BYTES
    );
    assert_eq!(
        SocketKind::Reviewer.max_frame_bytes(),
        MAX_CONTROL_FRAME_BYTES
    );
    assert_eq!(
        SocketKind::Foremand.max_frame_bytes(),
        MAX_CONTROL_FRAME_BYTES
    );
    assert_eq!(SocketKind::Relay.max_frame_bytes(), MAX_CONTROL_FRAME_BYTES);
}

#[test]
fn foremand_socket_defaults_follow_lane_authority_and_absolute_state_dirs() {
    for (xdg, home, lane, expected) in [
        (
            "/xdg",
            "/h",
            false,
            Some("/xdg/foreman/control/foremand.sock"),
        ),
        (
            "relative",
            "/h",
            false,
            Some("/h/.local/state/foreman/control/foremand.sock"),
        ),
        ("relative", "relative", false, None),
        ("/xdg", "/h", true, Some(FOREMAND_LANE_SOCKET_PATH)),
        (
            "relative",
            "relative",
            true,
            Some(FOREMAND_LANE_SOCKET_PATH),
        ),
    ] {
        let env = |key: &str| match key {
            "FOREMAN_SOCKET" => Some(OsString::from("  ")),
            "XDG_STATE_HOME" => Some(OsString::from(xdg)),
            "HOME" => Some(OsString::from(home)),
            _ => None,
        };
        let path = resolve_socket_path(SocketKind::Foremand, None, lane, env);
        match expected {
            Some(pathname) => assert_eq!(path.unwrap(), Path::new(pathname)),
            None => assert!(matches!(path, Err(RpcClientError::MissingSocketPath))),
        }
    }
}

#[test]
fn lane_authority_requires_an_explicit_numeric_foremand_peer_uid() {
    let key = SocketKind::Foremand.uid_env();
    for (raw, expected) in [(None, None), (Some(" 42 "), Some(42)), (Some("0"), Some(0))] {
        assert_eq!(
            env_expected_uid(key, raw.map(OsStr::new)).unwrap(),
            expected
        );
    }
    for raw in [b"".as_slice(), b"  ", b"no", b"-1", b"4294967296", b"\xff"] {
        assert!(
            matches!(env_expected_uid(key, Some(OsStr::from_bytes(raw))), Err(RpcClientError::InvalidPeerUidEnv(ref name)) if name == key)
        );
    }
    for (env_uid, lane, expected) in [
        (None, false, Some(42)),
        (None, true, None),
        (Some(7), true, Some(7)),
        (Some(7), false, Some(7)),
    ] {
        let uid = foremand_peer_uid(env_uid, lane, || 42);
        match expected {
            Some(want) => assert_eq!(uid.unwrap(), want),
            None => assert!(matches!(uid, Err(RpcClientError::MissingDaemonUid))),
        }
    }
}

#[test]
fn peer_uid_poisoning_envelope_mismatch_and_sink_pipe_separation() {
    let dir = tempfile::TempDir::new().unwrap();
    let sock = dir.path().join("c.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let srv = std::thread::spawn(move || {
        let (_s1, _) = listener.accept().unwrap();
        for is_stream in [true, false] {
            let (mut s, _) = listener.accept().unwrap();
            let req: RpcRequest = read_json_frame_sync(&mut s, MAX_CONTROL_FRAME_BYTES)
                .unwrap()
                .unwrap();
            let resp = if is_stream {
                RpcResponse::stream_chunk(req.id, serde_json::json!({}))
            } else {
                RpcResponse::ok(req.id, serde_json::json!({}))
            };
            write_json_frame_sync(&mut s, &resp, MAX_CONTROL_FRAME_BYTES).unwrap();
        }
    });
    let (to, me, empty) = (
        Some(Duration::from_secs(2)),
        current_euid(),
        serde_json::json!({}),
    );
    let bad = RpcClient::connect(&sock, to, to, me.wrapping_add(1));
    assert!(matches!(
        bad,
        Err(RpcClientError::Ipc(IpcError::PeerUidMismatch { .. }))
    ));

    let mut c2 = RpcClient::connect(&sock, to, to, me).unwrap();
    assert!(matches!(
        c2.call("reviewer.ping", empty.clone()),
        Err(RpcClientError::Ipc(IpcError::UnexpectedStream))
    ));
    assert!(matches!(
        c2.call("reviewer.ping", empty.clone()),
        Err(RpcClientError::Ipc(IpcError::Poisoned))
    ));

    let mut c3 = RpcClient::connect(&sock, to, to, me).unwrap();
    let r3 = c3.call_stream_until("events.subscribe", empty.clone(), None, |_| {
        Ok(StreamControl::Continue)
    });
    assert!(matches!(
        r3,
        Err(RpcClientError::Ipc(IpcError::UnexpectedNonStream))
    ));
    assert!(matches!(
        c3.call("ping", empty),
        Err(RpcClientError::Ipc(IpcError::Poisoned))
    ));
    srv.join().unwrap();

    let pipe = || io::Error::new(io::ErrorKind::BrokenPipe, "");
    assert!(RpcClientError::StreamSink(pipe()).is_sink_broken_pipe());
    assert!(!RpcClientError::Ipc(IpcError::Io(pipe())).is_sink_broken_pipe());
}
