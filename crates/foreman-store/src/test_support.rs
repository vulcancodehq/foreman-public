//! Feature-gated temporary stores and record builders for integration tests.

use std::ops::Deref;
use std::path::Path;

use foreman_protocol::observability::{GenerationRole, GenerationRoute};
use foreman_protocol::{HarnessKind, IssueRelationKind, LaneAccount, LaneState, MergeableLocal};
use tempfile::TempDir;

use crate::{
    IssueRecord, IssueRelation, LaneRecord, NewLaneGeneration, PrCheckClaimRequest, PullRecord,
    RepoRecord, SchemaProfile, Store, StoreConfig, StoreResult,
};

/// Owns a SQLite store and its temporary directory.
pub struct TempStore {
    store: Store,
    _dir: TempDir,
}

impl TempStore {
    pub fn open() -> StoreResult<Self> {
        Self::open_with_config(StoreConfig::default())
    }

    pub fn open_with_profile(profile: SchemaProfile) -> StoreResult<Self> {
        Self::open_with_config(StoreConfig::default().with_schema_profile(profile))
    }

    pub fn open_with_config(mut config: StoreConfig) -> StoreResult<Self> {
        let dir = TempDir::new()?;
        config.initial_now_unix.get_or_insert(1_700_000_000);
        let store = Store::open_with_config(dir.path().join("store.sqlite"), config)?;
        Ok(Self { store, _dir: dir })
    }

    pub fn path(&self) -> &Path {
        self.store.path()
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Shuts down the current handle and opens the same database with the original configuration.
    pub async fn reopen(&mut self) -> StoreResult<()> {
        self.store.shutdown().await?;
        self.store = Store::open_with_config(self.path(), self.store.config().clone())?;
        Ok(())
    }
}

impl Deref for TempStore {
    type Target = Store;

    fn deref(&self) -> &Self::Target {
        self.store()
    }
}

/// Minimal [`RepoRecord`] on `main` with all optional metadata fields `None`.
pub fn make_repo(repo: &str) -> RepoRecord {
    RepoRecord {
        repo: repo.to_owned(),
        checkout_path: None,
        default_branch: "main".to_owned(),
        default_sha: None,
        config_yaml: None,
        config_sha: None,
        release_source_json: None,
        etag_issues: None,
        etag_pulls: None,
        last_sync_at: None,
    }
}

/// Populated [`RepoRecord`] with checkout, config, release source, and ETag fields set.
pub fn make_repo_populated(repo: &str) -> RepoRecord {
    RepoRecord {
        checkout_path: Some(format!("/workspaces/{repo}")),
        default_sha: Some("000111".to_owned()),
        config_yaml: Some("version: 1\n".to_owned()),
        config_sha: Some("cfgsha".to_owned()),
        release_source_json: Some(r#"{"kind":"workflow"}"#.to_owned()),
        etag_issues: Some(r#"W/"iss-1""#.to_owned()),
        etag_pulls: Some(r#"W/"pr-1""#.to_owned()),
        last_sync_at: Some(1_700_000_000),
        ..make_repo(repo)
    }
}

/// Standard [`IssueRecord`] fixture.
pub fn make_issue(repo: &str, number: u64, state: &str) -> IssueRecord {
    IssueRecord {
        repo: repo.to_owned(),
        number,
        state: state.to_owned(),
        title: format!("Issue #{number}"),
        body: format!("Body for #{number}"),
        labels: vec!["area:store".to_owned(), "priority:p1".to_owned()],
        milestone: Some("v2".to_owned()),
        issue_type: Some("Feature".to_owned()),
        foreman_block_json: Some(r#"{"depends_on":[]}"#.to_owned()),
        updated_at: 1_700_000_000 + number as i64,
    }
}

/// Standard [`PullRecord`] fixture.
pub fn make_pull(repo: &str, number: u64, head_sha: &str, base_sha: &str) -> PullRecord {
    PullRecord {
        repo: repo.to_owned(),
        number,
        state: "open".to_owned(),
        draft: false,
        branch: format!("feat/{number}"),
        head_sha: head_sha.to_owned(),
        base_sha: base_sha.to_owned(),
        merge_base_sha: None,
        closing_issues: Vec::new(),
        auto_merge: false,
        mergeable_local: MergeableLocal::Unknown,
        conflicting_files: None,
        checks_json: "[]".to_owned(),
        reviews_json: "[]".to_owned(),
        updated_at: 1_700_000_010,
    }
}

/// Standard [`LaneRecord`] in [`LaneState::Starting`].
pub fn starting_lane(attempt_id: &str, repo: &str, issue: u64, attempt_num: u32) -> LaneRecord {
    LaneRecord {
        attempt_id: attempt_id.to_owned(),
        repo: repo.to_owned(),
        issue,
        attempt_num,
        state: LaneState::Starting,
        route: "claude:opus".to_owned(),
        account: LaneAccount::Primary,
        skill: None,
        role_selection: None,
        pid: None,
        start_time_ns: None,
        thread_id: None,
        workspace_path: Some(format!("/worktrees/{attempt_id}")),
        port_base: Some(4100),
        capability_id: Some("cap-1".to_owned()),
        token_sha256: None,
        token_exp_unix: None,
        pr_number: None,
        exit_cause: None,
        started_at: 1_700_000_000,
        ended_at: None,
        retirement: None,
        spawn_attempted: false,
    }
}

/// Standard [`NewLaneGeneration`] of a primary Claude implementer.
pub fn new_generation(started_at_ms: i64) -> NewLaneGeneration {
    NewLaneGeneration {
        role: Some(GenerationRole::Implementer),
        route: GenerationRoute::Primary,
        account: LaneAccount::Primary,
        harness: Some(HarnessKind::Claude),
        provider: None,
        model: Some("opus".to_owned()),
        effort: Some("high".to_owned()),
        started_at_ms,
        provision_ms: Some(118),
        spawn_ms: Some(16),
        context_window_tokens: None,
        auto_compact_tokens: None,
    }
}

/// Concise [`IssueRelation`] builder for DAG/CTE tests.
pub fn make_relation(
    parent_or_blocked: u64,
    child_or_blocker: u64,
    kind: IssueRelationKind,
) -> IssueRelation {
    IssueRelation {
        parent_or_blocked,
        child_or_blocker,
        kind,
    }
}

/// Standard [`PrCheckClaimRequest`] builder for QA PR-check claim/fencing tests.
pub fn make_pr_check_claim(
    repo: &str,
    pr: u64,
    head_sha: &str,
    run_id: &str,
    started_at: i64,
) -> PrCheckClaimRequest {
    PrCheckClaimRequest {
        repo: repo.to_owned(),
        pr,
        head_sha: head_sha.to_owned(),
        name: "Visual QA".to_owned(),
        round: 1,
        run_id: run_id.to_owned(),
        config_commit: "c".repeat(40),
        config_digest: "d".repeat(64),
        dep_manifest_hash: None,
        started_at,
    }
}
