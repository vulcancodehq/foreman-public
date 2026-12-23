//! Unpublished `foreman-brokerd` host that issues synthetic tokens and opens no network connection.

use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use foreman_brokerd::config::{BrokerConfig, default_config_path};
use foreman_brokerd::secrets::load_reviewer_credential_file;
use foreman_brokerd::server::{BrokerServer, BrokerService};
use foreman_brokerd::test_support::{FakeTokenIssuer, test_secrets};
use foreman_brokerd::traits::{InMemoryRateLimitReporter, IssuedToken};
use foreman_e2e::Flags;
use foreman_ipc::{
    BoundUnixSocket, Clock, DEFAULT_LOG_DIR, SystemClock, build_multi_thread_runtime,
    effective_home_dir, init_daemon_tracing, parse_octal_mode, prebind_and_drop_privileges,
    set_private_umask, shutdown_signal_channel,
};
use foreman_protocol::{BROKER_SOCKET, EXIT_OK, EXIT_USAGE_OR_ERROR};

const TOKEN_LIFETIME: Duration = Duration::from_secs(3600);

const NAME: &str = "foreman-e2e-brokerd";
/// The flags that the launchd job of `foreman-brokerd` passes, and those that a test needs.
const FLAGS: [&str; 5] = [
    "--run-as",
    "--socket",
    "--socket-mode",
    "--config",
    "--home",
];
const DEFAULT_SOCKET_MODE: &str = "666";

fn main() -> ExitCode {
    set_private_umask();
    if std::env::args().skip(1).eq(["--version"]) {
        println!("{NAME} {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::from(EXIT_OK as u8);
    }
    init_daemon_tracing(true);
    match Flags::parse(std::env::args().skip(1), &FLAGS).and_then(run) {
        Ok(()) => ExitCode::from(EXIT_OK as u8),
        Err(error) => {
            eprintln!("{NAME}: {error}");
            ExitCode::from(EXIT_USAGE_OR_ERROR as u8)
        }
    }
}

fn text(error: impl Display) -> String {
    error.to_string()
}

fn run(mut flags: Flags) -> Result<(), String> {
    let socket_mode = flags.optional("--socket-mode")?;
    let mode = parse_octal_mode(socket_mode.as_deref().unwrap_or(DEFAULT_SOCKET_MODE))?;
    let socket = flags.optional("--socket")?.map(PathBuf::from);
    let requested = socket.clone();
    let mut bound = prebind_and_drop_privileges(
        flags.optional("--run-as")?.as_deref(),
        &[requested.unwrap_or_else(|| PathBuf::from(BROKER_SOCKET))],
        mode,
        Path::new(DEFAULT_LOG_DIR),
    )
    .map_err(text)?;
    let home = effective_home_dir(
        flags.optional("--home")?.map(PathBuf::from),
        bound.target_home(),
        "/var/lib/foreman-broker",
    );
    let config_path = flags
        .optional("--config")?
        .map_or_else(|| default_config_path(&home), PathBuf::from);
    let mut config = BrokerConfig::load_from_file(&config_path, None, Some(&home)).map_err(text)?;
    config.apply_cli_overrides(socket);
    let listener = bound.listener(&config.socket_path, mode).map_err(text)?;
    let service = synthetic_service(config, &home)?;
    build_multi_thread_runtime()
        .map_err(text)?
        .block_on(serve(service, listener, mode))
}

/// The service refuses a token for an App without a key, so each App gets a placeholder.
fn synthetic_service(config: BrokerConfig, home: &Path) -> Result<BrokerService, String> {
    let mut secrets = test_secrets(&config, "synthetic").map_err(text)?;
    secrets.reviewer_credential_env =
        load_reviewer_credential_file(&config.reviewer_credential_path, None, Some(home))
            .map_err(text)?;
    let issuer = FakeTokenIssuer::with_response(|_, request| {
        let token = format!("foreman-e2e-{}", request.kind.as_str());
        let expires_at = SystemClock.now_utc() + TOKEN_LIFETIME;
        Ok(IssuedToken {
            app_slug: Some(format!("foreman-e2e-app-{}", request.app_id)),
            ..FakeTokenIssuer::issued_token(request, token, expires_at)
        })
    });
    Ok(BrokerService::new(
        config,
        secrets,
        Arc::new(issuer),
        Arc::new(InMemoryRateLimitReporter::default()),
        Arc::new(SystemClock),
    ))
}

async fn serve(
    service: BrokerService,
    listener: Option<BoundUnixSocket>,
    mode: u32,
) -> Result<(), String> {
    let service = Arc::new(service);
    let socket = service.config().socket_path.clone();
    let server = match listener {
        Some(listener) => BrokerServer::from_bound_os(listener, service),
        None => BrokerServer::bind_os(&socket, service, mode),
    }
    .map_err(text)?;
    eprintln!("{NAME}: listening on {}", server.socket_path().display());
    server.serve(shutdown_signal_channel()).await.map_err(text)
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use foreman_brokerd::test_support::test_config;
    use foreman_protocol::{
        CapabilityAudience, CapabilitySecret, ExpectedBinding, LaneAccount, PeerRole, RpcRequest,
        verify_capability,
    };
    use foreman_test_support::test_uid_role_map;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;

    const REPO: &str = "acme/foreman-e2e-fixture";
    const EVIDENCE: &str = "acme/foreman-e2e-evidence";

    async fn call(service: &BrokerService, role: PeerRole, op: &str, params: Value) -> Value {
        let request = RpcRequest::new(op, params);
        let response = service.handle_request(Some(role), request).await;
        assert!(response.is_ok(), "{op}: {response:?}");
        response.result().unwrap().clone()
    }

    #[tokio::test]
    async fn synthetic_service_issues_role_tokens_and_real_revocable_capabilities() {
        let dir = TempDir::new().unwrap();
        let socket = dir.path().join("broker.sock");
        let mut config = test_config(socket, REPO, Some(EVIDENCE), test_uid_role_map()).unwrap();
        config.reviewer_credential_path = dir.path().join("absent.json");
        let service = synthetic_service(config, dir.path()).unwrap();

        for (role, op, repo) in [
            (PeerRole::Relay, "lane_token", REPO),
            (PeerRole::Reviewer, "reviewer_token", REPO),
            (PeerRole::Qa, "qa_token", REPO),
            (PeerRole::Qa, "qa_evidence_token", EVIDENCE),
            (PeerRole::Qa, "qa_evidence_read_token", EVIDENCE),
        ] {
            let params = json!({ "repo": repo });
            let issued = call(&service, role, &format!("broker.{op}"), params).await;
            assert_eq!(issued["token"], format!("foreman-e2e-{op}"), "{op}");
        }

        let mint = json!({
            "repo": REPO,
            "issue": 7,
            "attempt_id": uuid::Uuid::new_v4(),
            "account": "primary",
            "ttl_secs": 600,
        });
        let minted = call(&service, PeerRole::Founder, "broker.capability.mint", mint).await;
        let synced = call(
            &service,
            PeerRole::Relay,
            "broker.capability.sync_secret",
            json!({}),
        )
        .await;
        let secret = URL_SAFE_NO_PAD
            .decode(synced["secret_b64"].as_str().unwrap())
            .unwrap();
        assert_eq!(secret.len(), 32);
        let token = minted["token"].as_str().unwrap();
        let now = SystemClock.now_unix();
        let verify = |secret: &[u8]| {
            let secret = CapabilitySecret::from_slice(secret).unwrap();
            let expected = ExpectedBinding::Repo {
                aud: CapabilityAudience::Relay,
                repo: REPO,
                account: LaneAccount::Primary,
            };
            verify_capability(&secret, token, now, expected, |_| false)
        };
        assert_eq!(verify(&secret).unwrap().issue, 7);
        assert!(verify(&[0; 32]).is_err());

        let capability = json!({ "cap_id": minted["claims"]["cap_id"] });
        for (op, revoked) in [
            ("capability.revoke", None),
            ("capability.is_revoked", Some(true)),
        ] {
            let role = match revoked {
                None => PeerRole::Founder,
                Some(_) => PeerRole::Relay,
            };
            let reply = call(&service, role, &format!("broker.{op}"), capability.clone()).await;
            assert!(
                revoked.is_none_or(|revoked| reply["revoked"] == revoked),
                "{reply}"
            );
        }
    }
}
