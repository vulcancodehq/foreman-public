use foreman_contract::lint::lint_snapshot;
use foreman_contract::report::format_lint;
use foreman_git::RepoSlug;
use foreman_protocol::{LintFindingView, LintParams, LintResult};

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};

pub async fn handle_lint(core: &DaemonCore, params: LintParams) -> ForemandResult<LintResult> {
    let slug = RepoSlug::parse(&params.repo)?.canonical();
    let name = slug.as_str();
    let repo_rec = core
        .store
        .get_repo(name)
        .await?
        .ok_or_else(|| ForemandError::NotFound {
            entity: "repo",
            key: name.to_owned(),
        })?;
    let catalog = core.require_live_repo_catalog(&repo_rec).await?;
    let mut state = core.load_repo_state(&repo_rec, false).await?;
    state.repo_catalog = Some(catalog);
    let snapshot = state.build_snapshot(&repo_rec);
    let report = lint_snapshot(&snapshot, params.config_yaml.as_deref());
    let rendered = format_lint(&snapshot, &report);
    let error_count = report
        .findings
        .iter()
        .filter(|f| f.severity == foreman_contract::Severity::Error)
        .count();
    let findings = report
        .findings
        .iter()
        .map(|f| LintFindingView {
            rule: f.rule.as_str().to_owned(),
            severity: f.severity,
            subject: f.subject.clone(),
            message: f.message.clone(),
        })
        .collect();
    Ok(LintResult {
        repo: report.repo,
        config_source: report.config_source.as_str().to_owned(),
        has_errors: error_count > 0,
        error_count,
        warning_count: report.findings.len().saturating_sub(error_count),
        findings,
        rendered,
    })
}
