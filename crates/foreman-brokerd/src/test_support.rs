//! Fake installation tokens and a Unix-socket harness for broker integration tests.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chrono::{DateTime, Utc};
use secrecy::SecretString;
use tempfile::TempDir;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::config::{AppConfig, BrokerConfig, BrokerConfigError, LanesAppConfig};
use crate::peer::{Clock, PeerAuthenticator, UidRoleMap};
use crate::policy::{PermissionLevel, default_lane_permissions};
use crate::secrets::{BrokerSecrets, SecretBytes};
use crate::server::{BrokerServer, BrokerServerLimits, BrokerService};
use crate::traits::{
    BoxFuture, InMemoryRateLimitReporter, IssuedToken, TokenIssueError, TokenIssueRequest,
    TokenIssuer, TokenKind,
};

/// Request metadata retained without copying App private keys.
#[derive(Debug, Clone)]
pub struct RecordedIssue {
    pub kind: TokenKind,
    pub app_id: u64,
    pub installation_id: u64,
    pub repo: String,
    pub permissions: BTreeMap<String, PermissionLevel>,
    pub force_refresh: bool,
}

type IssueToken =
    dyn Fn(usize, &TokenIssueRequest<'_>) -> Result<IssuedToken, TokenIssueError> + Send + Sync;
type CachedTokens = HashMap<(TokenKind, u64, String), IssuedToken>;

pub struct FakeTokenIssuer {
    issue: Box<IssueToken>,
    requests: Mutex<Vec<RecordedIssue>>,
    mint_count: AtomicUsize,
    cache: Option<Mutex<CachedTokens>>,
}

impl FakeTokenIssuer {
    pub fn static_token(token: impl Into<SecretString>, expires_at: DateTime<Utc>) -> Self {
        let token = token.into();
        Self::with_response(move |_, req| Ok(Self::issued_token(req, token.clone(), expires_at)))
    }

    pub fn formatted(
        expires_at: DateTime<Utc>,
        format_token: impl Fn(usize, &TokenIssueRequest<'_>) -> String + Send + Sync + 'static,
    ) -> Self {
        Self::with_response(move |n, req| {
            Ok(Self::issued_token(req, format_token(n, req), expires_at))
        })
    }

    /// Overrides token issuance with a response or error derived from the one-based mint number.
    pub fn with_response(
        issue: impl Fn(usize, &TokenIssueRequest<'_>) -> Result<IssuedToken, TokenIssueError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            issue: Box::new(issue),
            requests: Mutex::default(),
            mint_count: AtomicUsize::new(0),
            cache: None,
        }
    }

    /// Reuses successful responses per token kind, App and repository for client cache-hit tests.
    pub fn with_cache(mut self) -> Self {
        self.cache = Some(Mutex::default());
        self
    }

    pub fn issued_token(
        req: &TokenIssueRequest<'_>,
        token: impl Into<SecretString>,
        expires_at: DateTime<Utc>,
    ) -> IssuedToken {
        IssuedToken {
            token: token.into(),
            expires_at,
            installation_id: Some(req.installation_id),
            cached: false,
            app_slug: None,
        }
    }

    pub fn call_count(&self) -> usize {
        self.recorded().len()
    }

    pub fn mint_count(&self) -> usize {
        self.mint_count.load(Ordering::SeqCst)
    }

    pub fn requests(&self) -> Vec<RecordedIssue> {
        self.recorded().clone()
    }

    pub fn last_issue(&self) -> Option<RecordedIssue> {
        self.recorded().last().cloned()
    }

    fn recorded(&self) -> MutexGuard<'_, Vec<RecordedIssue>> {
        self.requests.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn issue(&self, req: &TokenIssueRequest<'_>) -> Result<IssuedToken, TokenIssueError> {
        let mint = || (self.issue)(self.mint_count.fetch_add(1, Ordering::SeqCst) + 1, req);
        let Some(cache) = &self.cache else {
            return mint();
        };
        let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (req.kind, req.app_id, req.repo.to_owned());
        if let Some(token) = cache.get(&key).filter(|_| !req.force_refresh) {
            return Ok(IssuedToken {
                token: token.token.clone(),
                app_slug: token.app_slug.clone(),
                cached: true,
                ..*token
            });
        }
        let token = mint()?;
        cache.insert(
            key,
            IssuedToken {
                token: token.token.clone(),
                app_slug: token.app_slug.clone(),
                ..token
            },
        );
        Ok(token)
    }
}

impl TokenIssuer for FakeTokenIssuer {
    fn issue_installation_token<'a>(
        &'a self,
        req: TokenIssueRequest<'a>,
    ) -> BoxFuture<'a, Result<IssuedToken, TokenIssueError>> {
        self.recorded().push(RecordedIssue {
            kind: req.kind,
            app_id: req.app_id,
            installation_id: req.installation_id,
            repo: req.repo.to_owned(),
            permissions: req.permissions.clone(),
            force_refresh: req.force_refresh,
        });
        Box::pin(std::future::ready(self.issue(&req)))
    }
}

/// Standard synthetic Apps and installation shared by broker socket tests.
pub fn test_config(
    socket_path: PathBuf,
    repo: &str,
    evidence_repo: Option<&str>,
    uid_map: UidRoleMap,
) -> Result<BrokerConfig, BrokerConfigError> {
    let installations = |slug: &str| {
        let owner = slug
            .split('/')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        BTreeMap::from([(owner, 7001)])
    };
    let app = |app_id, key_path: &str, slug: &str| AppConfig {
        app_id,
        installation_ids: installations(slug),
        key_path: key_path.into(),
    };
    BrokerConfig {
        socket_path,
        repositories: vec![repo.to_owned()],
        lanes_app: LanesAppConfig {
            app_id: 101,
            installation_ids: installations(repo),
            key_path: "/unused/lanes.pem".into(),
            permissions: default_lane_permissions(),
        },
        reviewer_app: app(102, "/unused/reviewer.pem", repo),
        control_plane_app: None,
        qa_app: evidence_repo.map(|_| app(103, "/unused/qa.pem", repo)),
        evidence_app: evidence_repo.map(|slug| app(104, "/unused/evidence.pem", slug)),
        qa_evidence_repository: evidence_repo.map(str::to_owned),
        workflow_app: None,
        reviewer_credential_path: "/unused/reviewer.json".into(),
        uid_map,
        token_cache_margin_secs: 600,
    }
    .validate()
}

/// Supplies a fresh capability secret and a test key for each configured App.
pub fn test_secrets(config: &BrokerConfig, pem: &str) -> io::Result<BrokerSecrets> {
    let key = || SecretBytes::try_from_string(pem.to_owned());
    let mut secrets = BrokerSecrets::try_generate()?;
    secrets.lanes_app_pem = Some(key()?);
    secrets.reviewer_app_pem = Some(key()?);
    secrets.qa_app_pem = config.qa_app.as_ref().map(|_| key()).transpose()?;
    secrets.evidence_app_pem = config.evidence_app.as_ref().map(|_| key()).transpose()?;
    secrets.workflow_app_pem = config.workflow_app.as_ref().map(|_| key()).transpose()?;
    Ok(secrets.with_control_plane_pem(
        config
            .control_plane_app
            .as_ref()
            .map(|_| key())
            .transpose()?,
    ))
}

/// A bound broker and its serving task, started on the caller's Tokio runtime.
pub struct TestBrokerHarness {
    socket_path: PathBuf,
    service: Arc<BrokerService>,
    issuer: Option<Arc<FakeTokenIssuer>>,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<io::Result<()>>,
    _dir: Option<TempDir>,
}

impl TestBrokerHarness {
    /// Creates a broker with the fake issuer and a socket in an owned temporary directory.
    pub fn start(
        auth: Arc<dyn PeerAuthenticator>,
        clock: Arc<dyn Clock>,
        issuer: FakeTokenIssuer,
        setup: impl FnOnce(PathBuf) -> (BrokerConfig, BrokerSecrets),
    ) -> io::Result<Self> {
        let dir = TempDir::new()?;
        let (config, secrets) = setup(dir.path().join("broker.sock"));
        let socket_path = config.socket_path.clone();
        let issuer = Arc::new(issuer);
        let service = Arc::new(BrokerService::new(
            config,
            secrets,
            issuer.clone(),
            Arc::new(InMemoryRateLimitReporter::default()),
            clock,
        ));
        let mut broker = Self::bind(&socket_path, service, auth)?;
        broker._dir = Some(dir);
        broker.issuer = Some(issuer);
        Ok(broker)
    }

    /// Serves an existing service at a caller-owned socket path.
    pub fn bind(
        socket_path: &Path,
        service: Arc<BrokerService>,
        auth: Arc<dyn PeerAuthenticator>,
    ) -> io::Result<Self> {
        BrokerServer::bind(socket_path, service, auth, 0o600).map(Self::serve)
    }

    pub fn bind_with_limits(
        socket_path: &Path,
        service: Arc<BrokerService>,
        auth: Arc<dyn PeerAuthenticator>,
        limits: BrokerServerLimits,
    ) -> io::Result<Self> {
        BrokerServer::bind_with_limits(socket_path, service, auth, 0o600, limits).map(Self::serve)
    }

    fn serve(server: BrokerServer) -> Self {
        let socket_path = server.socket_path().to_owned();
        let service = server.service().clone();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(server.serve(shutdown_rx));
        Self {
            socket_path,
            service,
            issuer: None,
            shutdown_tx,
            task,
            _dir: None,
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn service(&self) -> &Arc<BrokerService> {
        &self.service
    }

    pub fn issuer(&self) -> Option<&FakeTokenIssuer> {
        self.issuer.as_deref()
    }

    pub async fn shutdown(mut self) -> io::Result<()> {
        self.shutdown_tx.send_replace(true);
        (&mut self.task).await.map_err(io::Error::other)?
    }
}

impl Drop for TestBrokerHarness {
    fn drop(&mut self) {
        self.task.abort();
    }
}
