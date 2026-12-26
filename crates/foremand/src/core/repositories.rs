use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use foreman_git::{RepoSlug, validate_commit_sha, validate_git_ref, validate_remote_url};
use foreman_protocol::IssueRelationKind;
use foreman_store::sidecar::OwedFollowUp;
use foreman_store::tracker::PullEffects;
use foreman_store::{IssueRelation, PullRecord, RepoRecord, RepoRegistration};
use tokio::sync::Mutex as TokioMutex;

use super::{DaemonCore, PersistedWatchEvent, RegisterRepoInput, canonical_repo_key};
use crate::error::{ForemandError, ForemandResult};

impl DaemonCore {
    /// Atomically updates `repos.default_sha` without clobbering concurrent ETag/config updates.
    pub async fn update_repo_default_sha(
        &self,
        repo: &str,
        default_sha: &str,
    ) -> ForemandResult<()> {
        let key = RepoSlug::parse(repo)?.canonical().as_str().to_owned();
        let sha = validate_commit_sha(default_sha)?;
        self.store.update_repo_default_sha(&key, &sha).await?;
        Ok(())
    }

    /// Compare-and-swap `repos.default_sha`: updates only when the current persisted SHA still
    /// matches `expected_prev`, preventing a slow sync from reverting a newer push webhook.
    pub async fn update_repo_default_sha_if_expected(
        &self,
        repo: &str,
        expected_prev: Option<&str>,
        new_sha: &str,
    ) -> ForemandResult<bool> {
        let key = RepoSlug::parse(repo)?.canonical().as_str().to_owned();
        let sha = validate_commit_sha(new_sha)?;
        Ok(self
            .store
            .update_repo_default_sha_if_expected(&key, expected_prev, &sha)
            .await?)
    }

    /// Atomically deletes a single issue relation edge without racing with sibling edges.
    pub async fn delete_issue_relation(
        &self,
        repo: &str,
        parent_or_blocked: u64,
        child_or_blocker: u64,
        kind: IssueRelationKind,
    ) -> ForemandResult<bool> {
        let key = RepoSlug::parse(repo)?.canonical().as_str().to_owned();
        if i64::try_from(parent_or_blocked).is_err() {
            return Err(ForemandError::InvalidParams(
                "parent issue out of range".into(),
            ));
        }
        if i64::try_from(child_or_blocker).is_err() {
            return Err(ForemandError::InvalidParams(
                "child issue out of range".into(),
            ));
        }
        Ok(self
            .store
            .delete_issue_relation(&key, parent_or_blocked, child_or_blocker, kind)
            .await?)
    }

    /// Atomically replaces all `issue_relations` rows of a single `kind` for `repo`, leaving
    /// other relation kinds untouched when hydration is only partially complete.
    pub async fn replace_issue_relations_for_kind(
        &self,
        repo: &str,
        kind: IssueRelationKind,
        relations: Vec<IssueRelation>,
    ) -> ForemandResult<()> {
        let key = RepoSlug::parse(repo)?.canonical().as_str().to_owned();
        self.store
            .replace_issue_relations_for_kind(&key, kind, relations)
            .await?;
        Ok(())
    }

    /// Commits a pull request change with its effects, then broadcasts its events and returns the
    /// follow-ups it owes. The caller holds [`Self::pr_lock`].
    pub(crate) async fn commit_pull(
        &self,
        pull: PullRecord,
        effects: PullEffects,
    ) -> ForemandResult<Vec<OwedFollowUp>> {
        let repo = canonical_repo_key(&pull.repo);
        let _guard = self.event_publish_lock.lock().await;
        let committed = self
            .store
            .upsert_pull_with_effects(pull, effects, self.clock.now_unix())
            .await?;
        for (seq, event) in committed.events {
            let _ = self.event_tx.send(PersistedWatchEvent {
                seq,
                repo: repo.clone(),
                event,
            });
        }
        Ok(committed.follow_ups)
    }

    /// Serializes a pull request's follow-ups. They take [`Self::pr_lock`] themselves, so this is
    /// a separate lock and must be taken first.
    pub(crate) fn follow_up_lock(&self, repo: &str, pr: u64) -> Arc<TokioMutex<()>> {
        let key = format!("follow-ups:{}", canonical_repo_key(repo));
        self.pr_locks.get((key, pr))
    }

    /// Atomically updates `repos.config_yaml` and `repos.config_sha` without clobbering sync cursors.
    pub async fn update_repo_config(
        &self,
        repo: &str,
        config_yaml: &str,
        config_sha: &str,
    ) -> ForemandResult<()> {
        let key = RepoSlug::parse(repo)?.canonical().as_str().to_owned();
        let sha = validate_commit_sha(config_sha)?;
        if self
            .store
            .update_repo_config(&key, config_yaml, &sha)
            .await?
        {
            self.report_unmergeable_visual_qa(&key, Some(config_yaml))
                .await?;
        }
        Ok(())
    }

    pub async fn register_repo(&self, input: RegisterRepoInput) -> ForemandResult<RepoRecord> {
        let repo = RepoSlug::parse(&input.repo)?
            .canonical()
            .as_str()
            .to_owned();
        let checkout_path = input
            .checkout_path
            .as_deref()
            .map(validate_checkout_path)
            .transpose()?;
        let default_branch = match input.default_branch {
            Some(b) => {
                validate_git_ref(&b).map_err(|e| ForemandError::InvalidParams(e.to_string()))?;
                Some(b)
            }
            None => None,
        };
        let default_sha = input
            .default_sha
            .as_deref()
            .map(|s| {
                validate_commit_sha(s).map_err(|e| ForemandError::InvalidParams(e.to_string()))
            })
            .transpose()?;
        let config_sha = input
            .config_sha
            .as_deref()
            .map(|s| {
                validate_commit_sha(s).map_err(|e| ForemandError::InvalidParams(e.to_string()))
            })
            .transpose()?;

        self.refuse_unmergeable_visual_qa(&repo, input.config_yaml.as_deref())?;
        let record = self
            .store
            .register_repo(RepoRegistration {
                repo,
                checkout_path,
                default_branch,
                default_sha,
                config_yaml: input.config_yaml,
                config_sha,
            })
            .await?;
        self.report_unmergeable_visual_qa(&record.repo, record.config_yaml.as_deref())
            .await?;
        Ok(record)
    }
}

fn is_forbidden_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
}

pub(crate) fn validate_checkout_path(raw: &str) -> ForemandResult<String> {
    if raw.trim().is_empty() {
        return Err(ForemandError::InvalidParams(
            "checkout_path must not be empty".to_owned(),
        ));
    }
    if raw.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(ForemandError::InvalidParams(
            "checkout_path contains NUL or control characters".to_owned(),
        ));
    }
    if raw.contains("://") {
        validate_checkout_url(raw)?;
        return Ok(raw.to_owned());
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(ForemandError::InvalidParams(
            "checkout_path must be an absolute path".to_owned(),
        ));
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir | Component::CurDir) {
            return Err(ForemandError::InvalidParams(
                "checkout_path must not contain '.' or '..'".to_owned(),
            ));
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(ForemandError::InvalidParams(
            "checkout_path must not be a symlink".to_owned(),
        ));
    }
    let mut cur = PathBuf::new();
    for comp in path.components() {
        cur.push(comp.as_os_str());
        if cur == path {
            break;
        }
        if let Ok(meta) = std::fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
            && meta.uid() != 0
        {
            return Err(ForemandError::InvalidParams(
                "checkout_path must not traverse user-owned symlinks".to_owned(),
            ));
        }
    }
    Ok(raw.to_owned())
}

fn validate_checkout_url(raw: &str) -> ForemandResult<()> {
    if raw.chars().any(char::is_whitespace) {
        return Err(ForemandError::InvalidParams(
            "checkout_path URL must not contain whitespace".to_owned(),
        ));
    }
    let authority = raw
        .split_once("://")
        .map_or("", |(_, rest)| rest)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    if authority.contains('"') || authority.contains('\\') {
        return Err(ForemandError::InvalidParams(
            "checkout_path URL authority contains forbidden characters".to_owned(),
        ));
    }
    let parsed = url::Url::parse(raw)
        .map_err(|e| ForemandError::InvalidParams(format!("invalid checkout_path URL: {e}")))?;
    if parsed.scheme() != "https" {
        return Err(ForemandError::InvalidParams(
            "checkout_path URL must use https://".to_owned(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ForemandError::InvalidParams(
            "checkout_path URL must not contain embedded userinfo".to_owned(),
        ));
    }
    validate_checkout_host(parsed.host())?;
    validate_remote_url(raw).map_err(|e| ForemandError::InvalidParams(e.to_string()))?;
    Ok(())
}

fn validate_checkout_host(host: Option<url::Host<&str>>) -> ForemandResult<()> {
    let reason = match host {
        Some(url::Host::Domain(domain))
            if domain.is_empty()
                || domain.contains('"')
                || domain.contains('\\')
                || domain.eq_ignore_ascii_case("localhost")
                || domain.to_ascii_lowercase().ends_with(".localhost") =>
        {
            "checkout_path URL host is invalid or loopback"
        }
        Some(url::Host::Ipv4(ip)) if is_forbidden_ipv4(ip) => {
            "checkout_path URL must not target loopback, private, or link-local IP"
        }
        Some(url::Host::Ipv6(ip)) if is_forbidden_ipv6(ip) => {
            "checkout_path URL must not target loopback, private, or link-local IP"
        }
        None => "checkout_path URL must include a host",
        Some(_) => return Ok(()),
    };
    Err(ForemandError::InvalidParams(reason.to_owned()))
}

fn is_forbidden_ipv6(ip: Ipv6Addr) -> bool {
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
        || ip.to_ipv4_mapped().is_some_and(is_forbidden_ipv4)
}
