//! Shared, repository-scoped GitHub credentials for the control plane.
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use foreman_git::{GitHttpAuth, RepoSlug};
use foreman_github::{
    DEFAULT_REFRESH_MARGIN, GitHubClient, GitHubError, InstallationToken, auth::token_sha256,
};
use foreman_runtime::BoxFuture;
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::{
    BrokerClient, Clock, DEFAULT_SIDECAR_PROBE_TIMEOUT, ForemandBuilder, ForemandError,
    ForemandResult, GitHubDeltaClient, GitHubTrackerWriteClient, MirrorAuthProvider,
};

#[derive(Default)]
enum Entry {
    #[default]
    Empty,
    Rejected([u8; 32]),
    Ready(InstallationToken),
}

type Slot = Arc<Mutex<Entry>>;

enum Source {
    Static(SecretString),
    App {
        app_id: Option<u64>,
        reviewer_app_id: Option<u64>,
        broker: Arc<dyn BrokerClient>,
        clock: Arc<dyn Clock>,
        slots: Mutex<HashMap<String, Slot>>,
    },
}

pub struct ControlPlaneTokenProvider {
    source: Source,
    margin: Duration,
}

impl fmt::Debug for ControlPlaneTokenProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ControlPlaneTokenProvider([REDACTED])")
    }
}

impl ControlPlaneTokenProvider {
    pub fn static_token(token: SecretString) -> Self {
        Self {
            source: Source::Static(token),
            margin: DEFAULT_REFRESH_MARGIN,
        }
    }

    /// The explicit override applies to every owner, including those without an installation.
    pub async fn discover(
        broker: Arc<dyn BrokerClient>,
        override_token: Option<SecretString>,
        clock: Arc<dyn Clock>,
    ) -> Option<Self> {
        if let Some(token) = override_token {
            return Some(Self::static_token(token));
        }
        let ping = tokio::time::timeout(DEFAULT_SIDECAR_PROBE_TIMEOUT, broker.ping())
            .await
            .ok()?
            .ok()?;
        if ping
            .telemetry
            .get("control_plane_app_configured")
            .and_then(Value::as_bool)
            != Some(true)
        {
            return None;
        }
        Some(Self {
            source: Source::App {
                app_id: ping
                    .telemetry
                    .get("control_plane_app_id")
                    .and_then(Value::as_u64)
                    .filter(|id| *id != 0),
                reviewer_app_id: ping
                    .telemetry
                    .get("reviewer_app_id")
                    .and_then(Value::as_u64)
                    .filter(|id| *id != 0),
                broker,
                clock,
                slots: Mutex::default(),
            },
            margin: DEFAULT_REFRESH_MARGIN,
        })
    }

    pub(crate) fn foreman_app_id(&self) -> Option<u64> {
        match self.source {
            Source::App { app_id, .. } => app_id,
            Source::Static(_) => None,
        }
    }

    pub(crate) fn reviewer_app_id(&self) -> Option<u64> {
        match self.source {
            Source::App {
                reviewer_app_id, ..
            } => reviewer_app_id,
            Source::Static(_) => None,
        }
    }

    pub fn with_refresh_margin(mut self, margin: Duration) -> Self {
        self.margin = margin;
        self
    }

    async fn token(
        &self,
        repo: &RepoSlug,
        client: Option<&GitHubClient>,
    ) -> ForemandResult<SecretString> {
        let (broker, clock, slots) = match &self.source {
            Source::App {
                broker,
                clock,
                slots,
                ..
            } => (broker, clock, slots),
            Source::Static(token) => return Ok(token.clone()),
        };
        let key = repo.canonical_key();
        let slot = slots.lock().await.entry(key.clone()).or_default().clone();
        let mut entry = slot.lock().await;
        if !matches!(&*entry, Entry::Ready(t) if t.is_fresh(clock.now_utc(), self.margin)) {
            let rejected = match &*entry {
                Entry::Rejected(digest) => Some(*digest),
                _ => None,
            };
            let mut minted = broker.control_plane_token(&key, rejected).await?;
            if !minted.is_fresh(clock.now_utc(), self.margin) {
                minted = broker
                    .control_plane_token(&key, Some(token_sha256(&minted.token)))
                    .await?;
            }
            if minted.token.expose_secret().trim().is_empty()
                || minted.installation_id == 0
                || !minted.is_fresh(clock.now_utc(), self.margin)
            {
                return Err(ForemandError::Broker(format!(
                    "invalid or expiring control-plane credential for {key}"
                )));
            }
            *entry = Entry::Ready(minted);
        }
        let Entry::Ready(current) = &*entry else {
            unreachable!("populated above")
        };
        if let Some(client) = client {
            client.register_token_installation(&current.token, current.installation_id);
        }
        Ok(current.token.clone())
    }

    async fn reject(&self, key: &str, digest: [u8; 32]) -> bool {
        let Source::App { slots, .. } = &self.source else {
            return false;
        };
        let Some(slot) = slots.lock().await.get(key).cloned() else {
            return false;
        };
        let mut entry = slot.lock().await;
        if matches!(&*entry, Entry::Ready(t) if token_sha256(&t.token) == digest) {
            *entry = Entry::Rejected(digest);
        }
        true
    }

    pub(crate) async fn request<T, F: Future<Output = Result<T, GitHubError>>>(
        &self,
        repo: &RepoSlug,
        client: &GitHubClient,
        send: impl Fn(SecretString) -> F,
    ) -> ForemandResult<T> {
        if let Source::Static(token) = &self.source {
            return Ok(send(token.clone()).await?);
        }
        let attempt = || async {
            let token = self.token(repo, Some(client)).await?;
            let digest = token_sha256(&token);
            let result = send(token).await;
            if result.as_ref().is_err_and(|e| e.status_code() == Some(401)) {
                self.reject(&repo.canonical_key(), digest).await;
            }
            result.map_err(ForemandError::GitHub)
        };
        match attempt().await {
            Err(ForemandError::GitHub(err)) if err.status_code() == Some(401) => attempt().await,
            result => result,
        }
    }
}

impl ForemandBuilder {
    /// Share a single credential cache and GitHub quota governor across the daemon.
    pub fn with_github(
        self,
        client: Arc<GitHubClient>,
        tokens: Arc<ControlPlaneTokenProvider>,
    ) -> Self {
        self.with_delta_client(Arc::new(GitHubDeltaClient::with_token_provider(
            client.clone(),
            tokens.clone(),
        )))
        .with_tracker_write(Arc::new(GitHubTrackerWriteClient::with_token_provider(
            client,
            tokens.clone(),
        )))
        .with_mirror_auth(tokens)
    }
}

impl MirrorAuthProvider for ControlPlaneTokenProvider {
    fn invalidate_auth(&self, repo: &RepoSlug, failed: &GitHttpAuth) -> BoxFuture<'_, bool> {
        let GitHttpAuth::Basic { password, .. } = failed;
        let digest = token_sha256(&SecretString::from(password.as_str()));
        let key = repo.canonical_key();
        Box::pin(async move { self.reject(&key, digest).await })
    }

    fn http_auth_for(
        &self,
        repo: &RepoSlug,
        remote_url: &str,
    ) -> BoxFuture<'_, ForemandResult<Option<GitHttpAuth>>> {
        let allowed = url::Url::parse(remote_url).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host_str() == Some("github.com")
                && url.username().is_empty()
                && url.password().is_none()
                && url.port().is_none()
        });
        let repo = repo.clone();
        Box::pin(async move {
            if !allowed {
                return Ok(None);
            }
            let token = self.token(&repo, None).await?;
            Ok(Some(GitHttpAuth::basic(
                "x-access-token",
                token.expose_secret(),
            )))
        })
    }
}
