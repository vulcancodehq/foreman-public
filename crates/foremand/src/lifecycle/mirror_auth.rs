use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use foreman_git::{
    BaseTreePin, GitError, GitHttpAuth, GitResult, RepoSlug, validate_commit_sha,
    validate_remote_url,
};
use foreman_runtime::BoxFuture;
use foreman_store::RepoRecord;
use secrecy::{ExposeSecret, SecretString};
use tokio::io::AsyncReadExt;

use crate::config::WorkspaceProvisioningMode;
use crate::error::{ForemandError, ForemandResult};
use crate::harness::{MAX_PAIR_CONFIG_BYTES, RepoPairSource};

use super::{LaneLifecycle, ws_err};

const MIRROR_TOKEN_ENV_VARS: [&str; 3] = ["FOREMAN_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"];
const MAX_RESOURCE_TREE_BYTES: usize = 16 * 1024 * 1024;
fn url_matches_allowed_https_host(raw: &str, allowed_hosts: &[String]) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if host.is_empty() || host.contains('"') || host.contains('\\') {
        return false;
    }
    allowed_hosts.iter().any(|h| host.eq_ignore_ascii_case(h))
}

/// Injectable provider supplying transient HTTP authentication for private HTTPS mirrors.
pub trait MirrorAuthProvider: Send + Sync {
    fn http_auth_for(
        &self,
        repo: &RepoSlug,
        remote_url: &str,
    ) -> BoxFuture<'_, ForemandResult<Option<GitHttpAuth>>>;

    /// Reject only the failed credential. Return true when a replacement can be requested.
    fn invalidate_auth(&self, _repo: &RepoSlug, _failed: &GitHttpAuth) -> BoxFuture<'_, bool> {
        Box::pin(std::future::ready(false))
    }
}

struct MirrorRemote {
    url: String,
    auth: Option<GitHttpAuth>,
}

async fn run_mirror_operation<T, F: Future<Output = GitResult<T>>>(
    provider: &dyn MirrorAuthProvider,
    repo: &RepoSlug,
    remote: &MirrorRemote,
    run: impl Fn(Option<GitHttpAuth>) -> F,
) -> ForemandResult<T> {
    let attempt = async |auth: Option<GitHttpAuth>| {
        let result = run(auth.clone()).await;
        let retry = match (&auth, &result) {
            (Some(creds), Err(GitError::GitCommand { stderr, .. }))
                if stderr.lines().any(git_auth_rejection) =>
            {
                provider.invalidate_auth(repo, creds).await
            }
            _ => false,
        };
        (result, retry)
    };
    let (result, retry) = attempt(remote.auth.clone()).await;
    if retry && let Some(auth) = provider.http_auth_for(repo, &remote.url).await? {
        return Ok(attempt(Some(auth)).await.0?);
    }
    Ok(result?)
}

fn git_auth_rejection(line: &str) -> bool {
    let Some(message) = line.strip_prefix("fatal: ") else {
        return false;
    };
    message.starts_with("Authentication failed for 'https://")
        || message.starts_with("could not read Username for 'https://")
        || (message.starts_with("unable to access 'https://")
            && (message.ends_with("': The requested URL returned error: 401")
                || message.ends_with("': The requested URL returned error: 403")))
}

#[derive(Clone)]
enum MirrorAuthSource {
    Env,
    Static(Option<(String, SecretString)>),
}

/// Default [`MirrorAuthProvider`] reading `FOREMAN_GITHUB_TOKEN` (fallback `GH_TOKEN`/`GITHUB_TOKEN`),
/// or explicit static credentials, strictly for allowlisted `https://` hosts (defaulting to
/// `github.com`). Never logs or persists tokens.
#[derive(Clone)]
pub struct EnvMirrorAuthProvider {
    allowed_hosts: Vec<String>,
    source: MirrorAuthSource,
}
impl Default for EnvMirrorAuthProvider {
    fn default() -> Self {
        Self::new()
    }
}
impl fmt::Debug for EnvMirrorAuthProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secret_dbg = match &self.source {
            MirrorAuthSource::Env => "Env",
            MirrorAuthSource::Static(Some(_)) => "Static([REDACTED])",
            MirrorAuthSource::Static(None) => "Static(None)",
        };
        f.debug_struct("EnvMirrorAuthProvider")
            .field("allowed_hosts", &self.allowed_hosts)
            .field("source", &secret_dbg)
            .finish()
    }
}
impl EnvMirrorAuthProvider {
    pub fn new() -> Self {
        Self::with_allowed_hosts(vec!["github.com".to_owned()])
    }
    pub fn with_allowed_hosts(allowed_hosts: Vec<String>) -> Self {
        Self {
            allowed_hosts,
            source: MirrorAuthSource::Env,
        }
    }
    pub fn with_secret_and_hosts(secret: SecretString, allowed_hosts: Vec<String>) -> Self {
        Self {
            allowed_hosts,
            source: MirrorAuthSource::Static(Some(("x-access-token".to_owned(), secret))),
        }
    }
    pub fn with_static_auth(auth: Option<GitHttpAuth>, allowed_hosts: Vec<String>) -> Self {
        let creds = auth.map(|GitHttpAuth::Basic { username, password }| {
            (username, SecretString::from(password))
        });
        Self {
            allowed_hosts,
            source: MirrorAuthSource::Static(creds),
        }
    }
}

impl MirrorAuthProvider for EnvMirrorAuthProvider {
    fn http_auth_for(
        &self,
        _repo: &RepoSlug,
        url: &str,
    ) -> BoxFuture<'_, ForemandResult<Option<GitHttpAuth>>> {
        let creds = if url_matches_allowed_https_host(url, &self.allowed_hosts) {
            match &self.source {
                MirrorAuthSource::Env => MIRROR_TOKEN_ENV_VARS.iter().find_map(|k| {
                    let raw = SecretString::from(std::env::var(k).ok()?);
                    let trimmed = raw.expose_secret().trim();
                    (!trimmed.is_empty()).then(|| {
                        (
                            "x-access-token".to_owned(),
                            SecretString::from(trimmed.to_owned()),
                        )
                    })
                }),
                MirrorAuthSource::Static(creds) => creds.clone(),
            }
        } else {
            None
        };
        Box::pin(async move {
            Ok(creds.and_then(|(user, secret)| {
                let t = secret.expose_secret().trim();
                (!t.is_empty()).then(|| GitHttpAuth::basic(user, t))
            }))
        })
    }
}

pub(super) enum LoadedRepoPair {
    Authoritative(AuthoritativeRepoPair),
    DeferredUntilMirrorReady,
}

pub(super) enum AuthoritativeRepoPair {
    None,
    CheckoutDir(PathBuf),
    /// A base tree that pruning leaves in place while this value lives.
    PinnedBaseDir(PathBuf, BaseTreePin),
    MirrorBlob {
        source_label: String,
        bytes: Vec<u8>,
    },
}

impl AuthoritativeRepoPair {
    pub(super) fn as_source(&self) -> RepoPairSource<'_> {
        match self {
            Self::None => RepoPairSource::None,
            Self::CheckoutDir(dir) => RepoPairSource::CheckoutDir(dir.as_path()),
            Self::PinnedBaseDir(dir, _pin) => RepoPairSource::CheckoutDir(dir.as_path()),
            Self::MirrorBlob {
                source_label,
                bytes,
            } => RepoPairSource::RawBytes {
                source_label: source_label.as_str(),
                bytes: bytes.as_slice(),
            },
        }
    }
}

enum PairMirror<'a> {
    Managed,
    Local(&'a Path),
}

fn pair_blob_oid<'a>(listing: &'a str, label: &str) -> ForemandResult<&'a str> {
    let bad_entry = || ForemandError::InvalidConfig {
        reason: format!("malformed git ls-tree entry for {label}"),
    };
    let (meta, name) = listing
        .trim_end_matches('\n')
        .split_once('\t')
        .ok_or_else(bad_entry)?;
    let mut fields = meta.split_whitespace();
    let (Some(mode), Some(object_type), Some(oid), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return Err(bad_entry());
    };
    if name != ".pair.json" {
        return Err(bad_entry());
    }
    if object_type != "blob" || !matches!(mode, "100644" | "100755") {
        return Err(ForemandError::InvalidConfig {
            reason: format!(
                "{label} must be a regular file blob (100644/100755), found {mode} {object_type}"
            ),
        });
    }
    validate_commit_sha(oid).map_err(|_| bad_entry())?;
    Ok(oid)
}

async fn read_bounded_git(
    path: &Path,
    args: &[&str],
    max_bytes: usize,
    description: &str,
) -> ForemandResult<Option<Vec<u8>>> {
    let io_err = |source| ForemandError::IoPath {
        path: path.to_owned(),
        source,
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut child = tokio::process::Command::new("git")
            .env_clear()
            .envs(std::env::var_os("PATH").map(|path| ("PATH", path)))
            .envs([
                ("LC_ALL", "C"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_NO_REPLACE_OBJECTS", "1"),
                ("GIT_TERMINAL_PROMPT", "0"),
            ])
            .args([std::ffi::OsStr::new("--git-dir"), path.as_os_str()])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(io_err)?;
        let mut bytes = Vec::new();
        child
            .stdout
            .take()
            .ok_or_else(|| ws_err("git subprocess has no stdout pipe"))?
            .take(max_bytes as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(io_err)?;
        if bytes.len() > max_bytes {
            return Err(ForemandError::InvalidConfig {
                reason: format!(
                    "{description} git output exceeds maximum size ({max_bytes} bytes)"
                ),
            });
        }
        let status = child.wait().await.map_err(io_err)?;
        Ok(status.success().then_some(bytes))
    })
    .await
    .map_err(|_| {
        ws_err(format!(
            "timed out reading {description} from {}",
            path.display()
        ))
    })?
}

fn resolve_local_repo_dir(repo_rec: &RepoRecord) -> Option<PathBuf> {
    configured_mirror_url(repo_rec.checkout_path.as_deref())
        .map(Path::new)
        .filter(|p| p.is_absolute() && p.is_dir())
        .map(Path::to_path_buf)
}

fn configured_mirror_url(remote_url: Option<&str>) -> Option<&str> {
    remote_url.map(str::trim).filter(|url| !url.is_empty())
}

#[derive(Clone)]
pub(super) struct GitCowContext {
    pub(super) mirror_path: PathBuf,
    pub(super) base_tree: PathBuf,
    /// Keeps `base_tree` and its Git snapshot in place until every clone is done.
    pub(super) _base_pin: BaseTreePin,
    pub(super) base_sha: String,
    pub(super) origin_url: String,
    pub(super) base_cache_hit: bool,
    /// Time spent on readying the mirror and the base tree.
    pub(super) base_refresh: Duration,
}

impl LaneLifecycle {
    async fn mirror_remote(&self, slug: &RepoSlug, url: String) -> ForemandResult<MirrorRemote> {
        let auth = self.mirror_auth.http_auth_for(slug, &url).await?;
        Ok(MirrorRemote { url, auth })
    }

    async fn local_github_mirror(
        &self,
        slug: &RepoSlug,
        checkout: &Path,
    ) -> ForemandResult<Option<MirrorRemote>> {
        let url = format!("https://github.com/{}.git", slug.canonical_key());
        validate_remote_url(&url)?;
        let candidate = if checkout.join(".git").exists() {
            let remote = self.mirror_remote(slug, url.clone()).await?;
            if remote.auth.is_some() {
                return Ok(Some(remote));
            }
            Some(remote)
        } else {
            None
        };
        if !self
            .mirrors
            .origin_url(slug)
            .await
            .is_ok_and(|origin| origin == url)
        {
            return Ok(None);
        }
        let remote = match candidate {
            Some(remote) => remote,
            None => self.mirror_remote(slug, url).await?,
        };
        if remote.auth.is_none() {
            return Err(ws_err(format!(
                "GitHub mirror credentials unavailable for {slug}"
            )));
        }
        Ok(Some(remote))
    }

    async fn registered_mirror_remote(
        &self,
        slug: &RepoSlug,
        url: &str,
    ) -> ForemandResult<MirrorRemote> {
        validate_remote_url(url)?;
        let checkout = Path::new(url);
        if checkout.is_absolute()
            && let Some(remote) = self.local_github_mirror(slug, checkout).await?
        {
            return Ok(remote);
        }
        self.mirror_remote(slug, url.to_owned()).await
    }

    async fn ensure_mirror(
        &self,
        slug: &RepoSlug,
        remote: &MirrorRemote,
    ) -> ForemandResult<PathBuf> {
        run_mirror_operation(self.mirror_auth.as_ref(), slug, remote, |auth| async move {
            self.mirrors
                .ensure_mirror_with_auth(slug, &remote.url, auth.as_ref())
                .await
        })
        .await
    }

    async fn fetch_from_remote(
        &self,
        slug: &RepoSlug,
        remote: &MirrorRemote,
    ) -> ForemandResult<()> {
        run_mirror_operation(self.mirror_auth.as_ref(), slug, remote, |auth| async move {
            self.mirrors
                .fetch_from_with_auth(slug, Some(&remote.url), auth.as_ref())
                .await
        })
        .await
    }

    /// Performs an authenticated incremental fetch for an existing repository bare mirror.
    pub async fn fetch_mirror(
        &self,
        slug: &RepoSlug,
        remote_url: Option<&str>,
    ) -> ForemandResult<()> {
        let remote = if let Some(url) = configured_mirror_url(remote_url) {
            let remote = self.registered_mirror_remote(slug, url).await?;
            if remote.url != url && self.mirrors.mirror_path(slug).join("HEAD").is_file() {
                self.ensure_mirror(slug, &remote).await?;
            }
            remote
        } else {
            self.mirror_remote(slug, self.mirrors.origin_url(slug).await?)
                .await?
        };
        self.fetch_from_remote(slug, &remote).await
    }

    /// Ensures the mirror exists and refreshes it from the resolved origin.
    /// Local working checkouts use GitHub HTTPS when repository credentials are available.
    /// Returns `Ok(None)` when no mirror exists and no `remote_url` is configured.
    pub async fn ensure_and_fetch_mirror(
        &self,
        slug: &RepoSlug,
        remote_url: Option<&str>,
    ) -> ForemandResult<Option<PathBuf>> {
        let mirror = self.mirrors.mirror_path(slug);
        let exists = mirror.join("HEAD").is_file();
        if let Some(url) = configured_mirror_url(remote_url) {
            let remote = self.registered_mirror_remote(slug, url).await?;
            let path = self.ensure_mirror(slug, &remote).await?;
            if exists {
                self.fetch_from_remote(slug, &remote).await?;
            }
            return Ok(Some(path));
        }
        if !exists {
            return Ok(None);
        }
        self.fetch_mirror(slug, None).await?;
        Ok(Some(mirror))
    }

    /// Makes `repo`'s bare mirror hold `sha`, or fails. Without a `checkout_path` it uses GitHub if
    /// there are credentials for it, else the origin of the mirror, and does nothing without both.
    pub(crate) async fn mirror_default_head(
        &self,
        repo: &RepoRecord,
        sha: &str,
    ) -> ForemandResult<()> {
        let slug = RepoSlug::parse(&repo.repo)?.canonical();
        if self.has_mirror_commit(&slug, sha).await.unwrap_or(false) {
            return Ok(());
        }
        let github = format!("https://github.com/{}.git", slug.as_str());
        let remote = if let Some(url) = configured_mirror_url(repo.checkout_path.as_deref()) {
            self.registered_mirror_remote(&slug, url).await?
        } else {
            let remote = self.mirror_remote(&slug, github).await?;
            if remote.auth.is_some() {
                remote
            } else if self.mirrors.mirror_path(&slug).join("HEAD").is_file() {
                let origin = self.mirrors.origin_url(&slug).await?;
                self.mirror_remote(&slug, origin).await?
            } else {
                return Ok(());
            }
        };
        self.ensure_mirror(&slug, &remote).await?;
        run_mirror_operation(self.mirror_auth.as_ref(), &slug, &remote, |auth| {
            let (slug, url) = (&slug, remote.url.as_str());
            async move {
                self.mirrors
                    .ensure_commit_from_with_auth(slug, sha, Some(url), auth.as_ref())
                    .await
            }
        })
        .await?;
        Ok(())
    }

    /// Returns whether `sha` is currently present in the bare mirror for `slug`.
    pub async fn has_mirror_commit(&self, slug: &RepoSlug, sha: &str) -> ForemandResult<bool> {
        Ok(self.mirrors.has_commit(slug, sha).await?)
    }

    pub(crate) async fn diagnostic_mirror_root(&self, peer_uid: u32) -> ForemandResult<PathBuf> {
        let root = self.mirrors.root().to_path_buf();
        let prep = Arc::clone(&self.workspace_access);
        tokio::task::spawn_blocking(move || {
            let root = root.canonicalize()?;
            if peer_uid != nix::unistd::geteuid().as_raw() {
                let peer = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(peer_uid))
                    .map_err(std::io::Error::from)?
                    .ok_or_else(|| {
                        ws_err(format!(
                            "no diagnostic account for socket peer uid {peer_uid}"
                        ))
                    })?;
                prep.grant_lane_code_access(&peer.name, &[&root.join("mirrors")])?;
            }
            Ok(root)
        })
        .await
        .map_err(std::io::Error::other)?
    }

    /// Returns `true` when `ancestor` is a known ancestor of `descendant` in the bare mirror.
    pub async fn is_mirror_ancestor(
        &self,
        slug: &RepoSlug,
        ancestor: &str,
        descendant: &str,
    ) -> bool {
        self.mirrors
            .merge_base(slug, ancestor, descendant)
            .await
            .ok()
            .flatten()
            .is_some_and(|mb| mb.eq_ignore_ascii_case(ancestor))
    }
    pub(super) async fn prepare_batch_base(
        &self,
        slug: &RepoSlug,
        repo: &RepoRecord,
        sha: String,
    ) -> ForemandResult<GitCowContext> {
        let started = Instant::now();
        let (mirror_path, origin_url) = self.prepare_mirror_commit(slug, repo, &sha).await?;
        let base_err = |e| ws_err(format!("base tree {}@{sha}: {e}", repo.repo));
        let pin = self
            .base_trees
            .pin_base_tree(slug, &sha)
            .map_err(base_err)?;
        let base = self
            .base_trees
            .refresh_base_tree(&mirror_path, slug, &sha)
            .await
            .map_err(base_err)?;
        Ok(GitCowContext {
            mirror_path,
            base_tree: base.path,
            _base_pin: pin,
            base_sha: sha,
            origin_url,
            base_cache_hit: base.cache_hit,
            base_refresh: started.elapsed(),
        })
    }
    pub(super) async fn ensure_repo_mirror_and_commit(
        &self,
        slug: &RepoSlug,
        repo_rec: &RepoRecord,
        base_sha: &str,
    ) -> ForemandResult<PathBuf> {
        let (mirror, _) = self.prepare_mirror_commit(slug, repo_rec, base_sha).await?;
        Ok(mirror)
    }

    async fn prepare_mirror_commit(
        &self,
        slug: &RepoSlug,
        repo: &RepoRecord,
        base_sha: &str,
    ) -> ForemandResult<(PathBuf, String)> {
        let mirror_path = self.mirrors.mirror_path(slug);
        let init_error = |e| ws_err(format!("mirror init for {slug}: {e}"));
        let remote = if let Some(url) = configured_mirror_url(repo.checkout_path.as_deref()) {
            let remote = self
                .registered_mirror_remote(slug, url)
                .await
                .map_err(init_error)?;
            self.ensure_mirror(slug, &remote)
                .await
                .map_err(init_error)?;
            remote
        } else {
            let url = match self.mirrors.origin_url(slug).await {
                Ok(url) => url,
                Err(GitError::MirrorNotFound { .. }) => {
                    return Err(ws_err(format!(
                        "no bare mirror or checkout_path for {slug}"
                    )));
                }
                Err(GitError::GitCommand {
                    exit_code: Some(1), ..
                }) if self.mirrors.has_commit(slug, base_sha).await? => {
                    let url = mirror_path.to_string_lossy().into_owned();
                    validate_remote_url(&url)?;
                    return Ok((mirror_path, url));
                }
                Err(err) => return Err(err.into()),
            };
            self.mirror_remote(slug, url).await?
        };
        run_mirror_operation(self.mirror_auth.as_ref(), slug, &remote, |auth| {
            let url = remote.url.as_str();
            async move {
                self.mirrors
                    .ensure_commit_from_with_auth(slug, base_sha, Some(url), auth.as_ref())
                    .await
            }
        })
        .await
        .map_err(|e| ws_err(format!("mirror commit {base_sha}: {e}")))?;
        Ok((mirror_path, remote.url))
    }

    pub(super) async fn read_resource_tree(
        repo: &RepoRecord,
        base_sha: Option<&str>,
        prepared_mirror: Option<&Path>,
    ) -> ForemandResult<Vec<String>> {
        let slug = &repo.repo;
        let invalid_source = |reason| {
            ws_err(format!(
                "sequential resource allocation for {slug}: {reason}"
            ))
        };
        let sha = base_sha
            .ok_or_else(|| invalid_source("missing base SHA".to_owned()))
            .and_then(|sha| {
                validate_commit_sha(sha).map_err(|err| invalid_source(err.to_string()))
            })?;
        let git_dir = if let Some(path) = prepared_mirror {
            path.to_owned()
        } else {
            let checkout = resolve_local_repo_dir(repo)
                .ok_or_else(|| invalid_source("no repository checkout".to_owned()))?;
            let dot_git = checkout.join(".git");
            if checkout.join("HEAD").is_file() && !dot_git.exists() {
                checkout
            } else {
                dot_git
            }
        };
        let description = format!("base tree {sha} for sequential resource allocation");
        let listing = read_bounded_git(
            &git_dir,
            &["ls-tree", "-r", "-z", "--name-only", &sha],
            MAX_RESOURCE_TREE_BYTES,
            &description,
        )
        .await
        .map_err(|err| ws_err(format!("cannot read {description} for {slug}: {err}")))?
        .ok_or_else(|| {
            ws_err(format!(
                "cannot read {description} in {} for {slug}",
                git_dir.display()
            ))
        })?;
        let paths = String::from_utf8(listing).map_err(|err| {
            ws_err(format!(
                "invalid path encoding in {description} for {slug}: {err}"
            ))
        })?;
        Ok(paths.split_terminator('\0').map(str::to_owned).collect())
    }

    pub(super) async fn load_trusted_repo_pair(
        &self,
        slug: &RepoSlug,
        repo_rec: &RepoRecord,
        base_sha: Option<&str>,
        allow_defer: bool,
    ) -> ForemandResult<LoadedRepoPair> {
        let defer = allow_defer
            && self.core.config.workspace_provisioning == WorkspaceProvisioningMode::GitCow;
        if let Some(sha) = base_sha {
            if let Ok(Some((base_dir, pin))) =
                self.base_trees.pin_existing_base_tree(slug, sha).await
            {
                return Ok(LoadedRepoPair::Authoritative(
                    AuthoritativeRepoPair::PinnedBaseDir(base_dir, pin),
                ));
            }
            if self.mirrors.mirror_path(slug).join("HEAD").is_file()
                && let Some(src) = self.read_bare_pair(slug, sha, PairMirror::Managed).await?
            {
                return Ok(LoadedRepoPair::Authoritative(src));
            }
        }
        if let Some(dir) = resolve_local_repo_dir(repo_rec) {
            if dir.join("HEAD").is_file() && !dir.join(".git").exists() {
                if let Some(sha) = base_sha
                    && let Some(src) = self
                        .read_bare_pair(slug, sha, PairMirror::Local(&dir))
                        .await?
                {
                    return Ok(LoadedRepoPair::Authoritative(src));
                }
            } else if !defer {
                return Ok(LoadedRepoPair::Authoritative(
                    AuthoritativeRepoPair::CheckoutDir(dir),
                ));
            }
        }
        Ok(if defer {
            LoadedRepoPair::DeferredUntilMirrorReady
        } else {
            LoadedRepoPair::Authoritative(AuthoritativeRepoPair::None)
        })
    }

    async fn read_bare_pair(
        &self,
        slug: &RepoSlug,
        sha: &str,
        mirror: PairMirror<'_>,
    ) -> ForemandResult<Option<AuthoritativeRepoPair>> {
        let sha = validate_commit_sha(sha).map_err(|e| ForemandError::InvalidConfig {
            reason: format!("invalid commit sha {sha:?} for {slug}: {e}"),
        })?;
        let path = match mirror {
            PairMirror::Managed => self.mirrors.mirror_path(slug),
            PairMirror::Local(path) => path.to_owned(),
        };
        let Some(listing) = read_bounded_git(
            &path,
            &["ls-tree", &sha, "--", ".pair.json"],
            1024,
            ".pair.json",
        )
        .await?
        else {
            return Ok(None);
        };
        if listing.is_empty() {
            return Ok(Some(AuthoritativeRepoPair::None));
        }
        let source_label = format!("{slug}:{sha}:.pair.json");
        let listing = std::str::from_utf8(&listing).map_err(|_| ForemandError::InvalidConfig {
            reason: format!("invalid git ls-tree output for {source_label}"),
        })?;
        let oid = pair_blob_oid(listing, &source_label)?;
        let bytes = match mirror {
            PairMirror::Managed => self
                .mirrors
                .cat_file(slug, &sha, ".pair.json", MAX_PAIR_CONFIG_BYTES as u64)
                .await
                .map_err(|err| match err {
                    GitError::BlobTooLarge { .. } => ForemandError::InvalidConfig {
                        reason: format!(
                            "{source_label} exceeds maximum size ({MAX_PAIR_CONFIG_BYTES} bytes)"
                        ),
                    },
                    err => ws_err(format!("failed to read {source_label} blob: {err}")),
                })?,
            PairMirror::Local(path) => read_bounded_git(
                path,
                &["cat-file", "blob", "--", oid],
                MAX_PAIR_CONFIG_BYTES,
                ".pair.json",
            )
            .await?
            .ok_or_else(|| ws_err(format!("failed to read {source_label} blob")))?,
        };
        Ok(Some(AuthoritativeRepoPair::MirrorBlob {
            source_label,
            bytes,
        }))
    }
}

#[cfg(test)]
mod mirror_tests {
    use super::*;
    use std::fs;
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command as StdCommand;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use foreman_git::MirrorManager;
    use foreman_runtime::LocalPosixRuntime;
    use foreman_store::{Store, test_support::make_repo};
    use foreman_test_support::{AtomicClock, TestGitRepo, git};

    use crate::core::DaemonCore;
    use crate::test_support::test_daemon_config;
    use crate::{InMemoryBrokerClient, SidecarEndpoints};

    const GITHUB_REMOTE: &str = "https://github.com/acme/app.git";
    const GITHUB_CREDENTIAL: &str = "fixture-mirror-credential";

    fn test_lifecycle(root: &Path, auth: EnvMirrorAuthProvider) -> LaneLifecycle {
        let config = test_daemon_config(root, None);
        config.ensure_directories().unwrap();
        let store = Store::open(&config.db_path).unwrap();
        let endpoints = SidecarEndpoints::with_broker(&config.broker_socket_path);
        let core = DaemonCore::new(
            config,
            store,
            Arc::new(InMemoryBrokerClient::new()),
            Arc::new(AtomicClock::new(0)),
            endpoints,
        )
        .unwrap();
        LaneLifecycle::new(
            Arc::new(core),
            Arc::new(LocalPosixRuntime::with_defaults().unwrap()),
            None,
            None,
            Some(Arc::new(auth)),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn stale_local_mirror_uses_authenticated_github() {
        use base64::Engine as _;
        const FIXTURE: &str = "FOREMAN_TEST_STALE_MIRROR_REMOTE";
        if let Some(remote) = std::env::var_os(FIXTURE) {
            let root = Path::new(&remote).parent().unwrap();
            check_authenticated_local_mirror(root, Path::new(&remote)).await;
            check_offline_local_mirrors(root, Path::new(&remote)).await;
            check_default_head_without_checkout(root, Path::new(&remote)).await;
            check_default_head_after_a_concurrent_clone(root, Path::new(&remote)).await;
            return;
        }

        let fixture = TestGitRepo::empty();
        fixture.commit_file("README.md", b"base\n", "base");
        fixture.push_ref("main");
        git(
            fixture.root(),
            &["clone", "--", fixture.origin_url(), "checkout"],
        );
        fixture.commit_file("README.md", b"next\n", "next");
        fixture.push_ref("main");

        let bin = fixture.root().join("bin");
        fs::create_dir(&bin).unwrap();
        let wrapper = bin.join("git");
        fs::write(
            &wrapper,
            r#"#!/bin/sh
set -eu
if /usr/bin/grep -Fq "$FOREMAN_TEST_STALE_MIRROR_HEADER" "${GIT_CONFIG_GLOBAL:-/dev/null}"; then
    set -- -c "url.$FOREMAN_TEST_STALE_MIRROR_REMOTE.insteadOf=https://github.com/acme/app.git" "$@"
    gate="${FOREMAN_TEST_STALE_MIRROR_REMOTE%/*}/clone-gate"
    case " $* " in
    *" clone "*)
        if [ -d "$gate" ]; then
            "$FOREMAN_TEST_REAL_GIT" "$@"
            exec 3<"$gate/release"
            echo cloned >"$gate/progress"
            read -r _ <&3
            exit 0
        fi
        ;;
    esac
fi
exec "$FOREMAN_TEST_REAL_GIT" "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
        let path = std::env::var_os("PATH").unwrap();
        let real_git = std::env::split_paths(&path)
            .map(|dir| dir.join("git"))
            .find(|git| git.is_absolute() && git.is_file())
            .unwrap();
        let path =
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap();
        let header = base64::engine::general_purpose::STANDARD
            .encode(format!("x-access-token:{GITHUB_CREDENTIAL}"));
        let output = StdCommand::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "lifecycle::mirror_auth::mirror_tests::stale_local_mirror_uses_authenticated_github",
            ])
            .env(FIXTURE, fixture.origin_url())
            .env("FOREMAN_TEST_STALE_MIRROR_HEADER", header)
            .env("FOREMAN_TEST_REAL_GIT", real_git)
            .env("PATH", path)
            .env("GIT_ALLOW_PROTOCOL", "file")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    async fn check_authenticated_local_mirror(root: &Path, remote: &Path) {
        let slug = RepoSlug::parse("acme/app").unwrap();
        let checkout = root.join("checkout");
        let checkout = checkout.to_str().unwrap();
        let base_sha = git(remote, &["rev-parse", "HEAD"]);
        let lifecycle = test_lifecycle(
            &root.join("authenticated"),
            EnvMirrorAuthProvider::with_secret_and_hosts(
                SecretString::from(GITHUB_CREDENTIAL),
                vec!["github.com".into()],
            ),
        );
        lifecycle
            .mirrors
            .ensure_mirror(&slug, checkout)
            .await
            .unwrap();
        assert!(!lifecycle.has_mirror_commit(&slug, &base_sha).await.unwrap());
        let mut repo = make_repo(slug.as_str());
        repo.checkout_path = Some(checkout.to_owned());

        let mirror = lifecycle
            .ensure_repo_mirror_and_commit(&slug, &repo, &base_sha)
            .await
            .unwrap();
        let batch = lifecycle
            .prepare_batch_base(&slug, &repo, base_sha)
            .await
            .unwrap();
        assert_eq!(batch.mirror_path, mirror);
        assert_eq!(batch.origin_url, GITHUB_REMOTE);
        assert_eq!(
            fs::read(batch.base_tree.join("README.md")).unwrap(),
            b"next\n"
        );

        lifecycle.fetch_mirror(&slug, Some(checkout)).await.unwrap();
        lifecycle
            .ensure_and_fetch_mirror(&slug, Some(checkout))
            .await
            .unwrap();
        assert_eq!(
            lifecycle.mirrors.origin_url(&slug).await.unwrap(),
            GITHUB_REMOTE
        );
        let config = fs::read_to_string(mirror.join("config")).unwrap();
        assert!(!config.contains(GITHUB_CREDENTIAL));
        assert!(!config.contains("extraHeader"));

        drop(lifecycle);
        let offline = test_lifecycle(
            &root.join("authenticated"),
            EnvMirrorAuthProvider::with_static_auth(None, vec!["github.com".into()]),
        );
        assert!(
            offline
                .ensure_and_fetch_mirror(&slug, Some(checkout))
                .await
                .is_err()
        );
        assert_eq!(
            offline.mirrors.origin_url(&slug).await.unwrap(),
            GITHUB_REMOTE
        );
    }

    fn advance_main(remote: &Path, message: &str) -> String {
        let tree = git(remote, &["rev-parse", "HEAD^{tree}"]);
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        let commit = ["commit-tree", &tree, "-p", "HEAD", "-m", message];
        let head = git(remote, &[&identity[..], &commit[..]].concat());
        git(remote, &["update-ref", "refs/heads/main", &head]);
        head
    }

    fn github_lifecycle(root: &Path) -> LaneLifecycle {
        let secret = SecretString::from(GITHUB_CREDENTIAL);
        let hosts = vec!["github.com".to_owned()];
        test_lifecycle(
            root,
            EnvMirrorAuthProvider::with_secret_and_hosts(secret, hosts),
        )
    }

    async fn check_default_head_without_checkout(root: &Path, remote: &Path) {
        let slug = RepoSlug::parse("acme/app").unwrap();
        let repo = make_repo(slug.as_str());
        assert_eq!(repo.checkout_path, None);
        let head = git(remote, &["rev-parse", "HEAD"]);
        let checkout = root.join("checkout");
        let checkout = checkout.to_str().unwrap();

        let anonymous = test_lifecycle(
            &root.join("anonymous"),
            EnvMirrorAuthProvider::with_static_auth(None, vec!["github.com".into()]),
        );
        anonymous.mirror_default_head(&repo, &head).await.unwrap();
        assert!(!anonymous.mirrors.mirror_path(&slug).exists());
        let mirrors = &anonymous.mirrors;
        mirrors.ensure_mirror(&slug, checkout).await.unwrap();
        assert!(anonymous.mirror_default_head(&repo, &head).await.is_err());
        assert_eq!(mirrors.origin_url(&slug).await.unwrap(), checkout);

        let unattended = github_lifecycle(&root.join("unattended"));
        let detached = github_lifecycle(&root.join("detached"));
        let mirrors = &detached.mirrors;
        mirrors.ensure_mirror(&slug, checkout).await.unwrap();
        for (case, lifecycle) in [
            ("no mirror", &unattended),
            ("stale mirror", &unattended),
            ("mirror of an old checkout", &detached),
        ] {
            let head = advance_main(remote, case);
            let held = lifecycle.has_mirror_commit(&slug, &head).await;
            assert!(!held.unwrap_or(false), "{case}");
            lifecycle.mirror_default_head(&repo, &head).await.unwrap();
            let held = lifecycle.has_mirror_commit(&slug, &head).await;
            assert!(held.unwrap(), "{case}");
            let origin = lifecycle.mirrors.origin_url(&slug).await.unwrap();
            assert_eq!(origin, GITHUB_REMOTE, "{case}");
        }

        let absent = "d".repeat(40);
        let error = unattended.mirror_default_head(&repo, &absent).await;
        let error = error.unwrap_err().to_string();
        assert!(error.contains(&absent), "{error}");
        assert!(!error.contains(GITHUB_CREDENTIAL), "{error}");
    }

    async fn check_default_head_after_a_concurrent_clone(root: &Path, remote: &Path) {
        let slug = RepoSlug::parse("acme/app").unwrap();
        let repo = make_repo(slug.as_str());
        let lifecycle = Arc::new(github_lifecycle(&root.join("concurrent")));
        let gate = root.join("clone-gate");
        fs::create_dir(&gate).unwrap();
        let paths = [gate.join("progress"), gate.join("release")];
        let made = StdCommand::new("mkfifo").args(&paths).status().unwrap();
        assert!(made.success());
        // Opened for both directions, a FIFO never waits for its other end.
        let [mut progress, mut release] = paths.map(|path| {
            fs::File::options()
                .read(true)
                .write(true)
                .open(path)
                .unwrap()
        });

        let first_head = advance_main(remote, "during the clone");
        let first = tokio::spawn({
            let (lifecycle, repo, head) = (lifecycle.clone(), repo.clone(), first_head.clone());
            let call =
                tokio::spawn(async move { lifecycle.mirror_default_head(&repo, &head).await });
            let mut progress = progress.try_clone().unwrap();
            async move {
                let result = call.await;
                progress.write_all(b"ended\n").unwrap();
                result.unwrap()
            }
        });
        let reached = tokio::task::spawn_blocking(move || {
            let mut line = [0; 7];
            let read = progress.read(&mut line).unwrap();
            line[..read].to_vec()
        });
        if reached.await.unwrap() != b"cloned\n" {
            panic!("the first call ended before its clone: {:?}", first.await);
        }
        let second_head = advance_main(remote, "after the clone");
        assert!(!lifecycle.mirrors.mirror_path(&slug).exists());
        let mut second = Box::pin(lifecycle.mirror_default_head(&repo, &second_head));
        let waits = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(second.as_mut().poll(cx).is_pending())
        });
        assert!(waits.await, "the second call waits for the clone");
        release.write_all(b"go\n").unwrap();

        first.await.unwrap().unwrap();
        second.await.unwrap();
        for head in [&first_head, &second_head] {
            assert!(lifecycle.has_mirror_commit(&slug, head).await.unwrap());
        }
        fs::remove_dir_all(&gate).unwrap();
    }

    async fn check_offline_local_mirrors(root: &Path, remote: &Path) {
        let slug = RepoSlug::parse("acme/app").unwrap();
        let checkout = root.join("checkout");
        let local_sha = git(&checkout, &["rev-parse", "HEAD"]);
        let remote_sha = git(remote, &["rev-parse", "HEAD"]);
        let auth = |host: &str| {
            EnvMirrorAuthProvider::with_secret_and_hosts(
                SecretString::from(GITHUB_CREDENTIAL),
                vec![host.into()],
            )
        };
        let mut repo = make_repo(slug.as_str());
        for (case, origin, sha, auth) in [
            (
                "working tree without credentials",
                checkout.as_path(),
                &local_sha,
                EnvMirrorAuthProvider::with_static_auth(None, vec!["github.com".into()]),
            ),
            (
                "working tree outside the allowlist",
                checkout.as_path(),
                &local_sha,
                auth("example.com"),
            ),
            ("bare repository", remote, &remote_sha, auth("github.com")),
        ] {
            let lifecycle = test_lifecycle(&root.join(case), auth);
            let url = origin.to_str().unwrap();
            repo.checkout_path = Some(url.to_owned());
            let batch = lifecycle
                .prepare_batch_base(&slug, &repo, sha.clone())
                .await
                .unwrap();
            assert_eq!(batch.origin_url, url, "{case}");
            lifecycle
                .ensure_and_fetch_mirror(&slug, Some(url))
                .await
                .unwrap();
            if origin == checkout {
                assert!(
                    lifecycle
                        .ensure_repo_mirror_and_commit(&slug, &repo, &remote_sha)
                        .await
                        .is_err()
                );
                assert!(
                    !lifecycle
                        .has_mirror_commit(&slug, &remote_sha)
                        .await
                        .unwrap()
                );
            }
            assert!(matches!(
                lifecycle
                    .fetch_mirror(
                        &slug,
                        Some("https://embedded-credential@github.com/acme/app.git")
                    )
                    .await,
                Err(ForemandError::Git(GitError::InvalidRemoteUrl { .. }))
            ));
            assert_eq!(
                lifecycle.mirrors.origin_url(&slug).await.unwrap(),
                url,
                "{case}"
            );
        }
    }

    #[tokio::test]
    async fn a_base_tree_in_use_by_a_launch_or_a_config_read_is_not_pruned() {
        let fixture = TestGitRepo::empty();
        let sha = fixture.commit_file("README.md", b"base\n", "base");
        fixture.push_ref("main");
        let storage = tempfile::tempdir().unwrap();
        let auth = EnvMirrorAuthProvider::with_static_auth(None, Vec::new());
        let lifecycle = test_lifecycle(storage.path(), auth);
        let slug = RepoSlug::parse("acme/app").unwrap();
        let mut repo = make_repo(slug.as_str());
        repo.checkout_path = Some(fixture.origin_url().to_owned());
        let prune = async || lifecycle.base_trees.prune_all_repos(0).await.unwrap();

        let launch = lifecycle
            .prepare_batch_base(&slug, &repo, sha.clone())
            .await
            .unwrap();
        let base = launch.base_tree.clone();
        let lane = launch.clone();
        drop(launch);
        assert_eq!(prune().await, 0);
        assert!(base.join("README.md").is_file());

        let load = async || {
            let loaded = lifecycle.load_trusted_repo_pair(&slug, &repo, Some(&sha), false);
            match loaded.await.unwrap() {
                LoadedRepoPair::Authoritative(pair) => pair,
                LoadedRepoPair::DeferredUntilMirrorReady => panic!("the pair was deferred"),
            }
        };
        let pair = load().await;
        drop(lane);
        assert!(matches!(pair.as_source(), RepoPairSource::CheckoutDir(dir) if dir == base));
        assert_eq!(prune().await, 0);
        assert!(base.join("README.md").is_file());

        drop(pair);
        assert_eq!(prune().await, 1);
        assert!(!base.exists());
        assert!(matches!(load().await, AuthoritativeRepoPair::None));
    }

    #[derive(Default)]
    struct RotatingAuth(AtomicUsize);

    impl MirrorAuthProvider for RotatingAuth {
        fn http_auth_for(
            &self,
            _: &RepoSlug,
            _: &str,
        ) -> BoxFuture<'_, ForemandResult<Option<GitHttpAuth>>> {
            let password = format!("credential-{}", self.0.load(Ordering::SeqCst));
            Box::pin(async move { Ok(Some(GitHttpAuth::basic("x-access-token", password))) })
        }

        fn invalidate_auth(&self, _: &RepoSlug, failed: &GitHttpAuth) -> BoxFuture<'_, bool> {
            let GitHttpAuth::Basic { password, .. } = failed;
            assert_eq!(
                password,
                &format!("credential-{}", self.0.fetch_add(1, Ordering::SeqCst))
            );
            Box::pin(std::future::ready(true))
        }
    }

    #[tokio::test]
    async fn localized_parent_retries_mirror_401_with_a_replacement() {
        use base64::Engine as _;
        const FIXTURE: &str = "FOREMAN_TEST_LOCALIZED_MIRROR";
        let Some(root) = std::env::var_os(FIXTURE) else {
            let dir = tempfile::tempdir().unwrap();
            let git = dir.path().join("git");
            let script = r#"#!/bin/sh
set -eu
printf '%s\n' "$LC_ALL" >> "$FOREMAN_TEST_LOCALIZED_MIRROR/locales"
if /usr/bin/grep -Fq "$REPLACEMENT" "$GIT_CONFIG_GLOBAL"; then
    for dest do :; done
    exec /bin/mkdir "$dest"
fi
prefix=Schwerwiegend
if [ "$LC_ALL" = C ]; then prefix=fatal; fi
echo "$prefix: unable to access 'https://github.com/acme/app.git/': The requested URL returned error: 401" >&2
exit 128
"#;
            fs::write(&git, script).unwrap();
            fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();
            let replacement =
                base64::engine::general_purpose::STANDARD.encode("x-access-token:credential-1");
            let output = StdCommand::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "lifecycle::mirror_auth::mirror_tests::localized_parent_retries_mirror_401_with_a_replacement",
                ])
                .env(FIXTURE, dir.path())
                .env("PATH", dir.path())
                .env("LC_ALL", "de_DE.UTF-8")
                .env("GIT_ALLOW_PROTOCOL", "")
                .env("REPLACEMENT", replacement)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                fs::read_to_string(dir.path().join("locales")).unwrap(),
                "C\nC\n"
            );
            return;
        };
        assert_eq!(std::env::var("LC_ALL").unwrap(), "de_DE.UTF-8");
        let mirrors = MirrorManager::new(PathBuf::from(root));
        let provider = RotatingAuth::default();
        let slug = RepoSlug::parse("acme/app").unwrap();
        let url = "https://github.com/acme/app.git";
        let (manager, repo) = (&mirrors, &slug);
        let remote = MirrorRemote {
            url: url.into(),
            auth: provider.http_auth_for(repo, url).await.unwrap(),
        };
        run_mirror_operation(&provider, repo, &remote, |auth| async move {
            manager
                .ensure_mirror_with_auth(repo, url, auth.as_ref())
                .await
        })
        .await
        .unwrap();
        assert_eq!(provider.0.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn private_mirror_retries_only_auth_rejection_and_discards_both_rejected_credentials() {
        let slug = RepoSlug::parse("acme/app").unwrap();
        let url = "https://github.com/acme/app.git";
        for (stderr, recover, attempts, rejected) in [
            (
                "fatal: Authentication failed for 'https://github.com/acme/app.git/'",
                true,
                2,
                1,
            ),
            (
                "fatal: could not read Username for 'https://github.com': terminal prompts disabled",
                true,
                2,
                1,
            ),
            (
                "fatal: unable to access 'https://github.com/acme/app.git/': The requested URL returned error: 401",
                false,
                2,
                2,
            ),
            (
                "fatal: unable to access 'https://github.com/acme/app.git/': The requested URL returned error: 403",
                true,
                2,
                1,
            ),
            ("fatal: couldn't find remote ref main", false, 1, 0),
            (
                "fatal: unable to access 'https://github.com/acme/app.git/': Connection timed out",
                false,
                1,
                0,
            ),
            (
                "remote: Authentication failed\nfatal: corrupt object 401",
                false,
                1,
                0,
            ),
        ] {
            let provider = RotatingAuth::default();
            let calls = AtomicUsize::new(0);
            let remote = MirrorRemote {
                url: url.into(),
                auth: provider.http_auth_for(&slug, url).await.unwrap(),
            };
            let result = run_mirror_operation(&provider, &slug, &remote, |auth| {
                let GitHttpAuth::Basic { password, .. } = auth.unwrap();
                let attempt = calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(password, format!("credential-{attempt}"));
                std::future::ready(if recover && attempt == 1 {
                    Ok(())
                } else {
                    Err(GitError::GitCommand {
                        program: "git".into(),
                        args: vec!["fetch".into()],
                        exit_code: Some(128),
                        stderr: stderr.into(),
                    })
                })
            })
            .await;
            assert_eq!(result.is_ok(), recover, "{stderr}");
            assert_eq!(calls.load(Ordering::SeqCst), attempts);
            assert_eq!(provider.0.load(Ordering::SeqCst), rejected);
        }
    }
}
