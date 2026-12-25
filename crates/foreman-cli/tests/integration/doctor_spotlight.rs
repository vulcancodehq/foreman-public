use std::os::unix::fs::symlink;

use serde_json::json;

use super::*;
use crate::doctor::DoctorReport;

#[test]
fn spotlight_reports_confirmed_indexing_and_skips_indeterminate_roots() {
    let temp = tempfile::tempdir().unwrap();
    let shared = temp.path().join("foreman");
    let workspace = shared.join("workspaces");
    let git = shared.join("git");
    let alias = shared.join("git-alias");
    let trash = temp.path().join("foreman-trash");
    let caches = temp.path().join("foreman-caches");
    let repo_with_wt = temp.path().join("repo-a");
    let worktrees = repo_with_wt.join(".worktrees");
    let repo_without_wt = temp.path().join("repo-b");
    let repo_symlink_wt = temp.path().join("repo-c");
    let missing = shared.join("missing");
    let file = shared.join("file");
    for path in [
        &workspace,
        &git,
        &trash,
        &caches,
        &worktrees,
        &repo_without_wt,
        &repo_symlink_wt,
    ] {
        fs::create_dir_all(path).unwrap();
    }
    symlink(&git, &alias).unwrap();
    symlink(&worktrees, repo_symlink_wt.join(".worktrees")).unwrap();
    fs::write(&file, "").unwrap();
    let daemon = json!({
        "workspaces_dir": workspace,
        "mirrors_dir": git,
        "bases_dir": alias,
        "trash_dir": trash,
    });
    let mut with_caches = daemon.clone();
    with_caches["caches_dir"] = json!(caches);
    let mut with_repos = daemon.clone();
    with_repos["repos"] = json!([
        { "checkout_path": repo_with_wt },
        { "checkout_path": repo_without_wt },
        { "checkout_path": repo_symlink_wt },
    ]);
    let mut missing_dir = daemon.clone();
    missing_dir["trash_dir"] = json!(missing);
    let mut invalid_dir = daemon.clone();
    invalid_dir["trash_dir"] = json!(file);
    let mut older_daemon = daemon.clone();
    older_daemon.as_object_mut().unwrap().remove("trash_dir");
    let excluded = || Ok(vec![shared.clone(), trash.clone()]);

    for (case, status, exclusions, volume, expected, warn_paths) in [
        (
            "active",
            &daemon,
            Ok(vec![]),
            Ok(Indexing::Active),
            CheckStatus::Warn,
            vec![&workspace, &git, &trash],
        ),
        (
            "only the configured trash directory is outside the excluded parent",
            &daemon,
            Ok(vec![shared.clone()]),
            Ok(Indexing::Active),
            CheckStatus::Warn,
            vec![&trash],
        ),
        (
            "configured caches_dir indexed warns",
            &with_caches,
            excluded(),
            Ok(Indexing::Active),
            CheckStatus::Warn,
            vec![&caches],
        ),
        (
            "configured caches_dir excluded passes",
            &with_caches,
            Ok(vec![shared.clone(), trash.clone(), caches.clone()]),
            Err("volume indexing status unavailable"),
            CheckStatus::Pass,
            vec![],
        ),
        (
            "existing repo .worktrees indexed warns while missing and symlinked .worktrees do not skip",
            &with_repos,
            excluded(),
            Ok(Indexing::Active),
            CheckStatus::Warn,
            vec![&worktrees],
        ),
        (
            "existing repo .worktrees excluded passes",
            &with_repos,
            Ok(vec![shared.clone(), trash.clone(), worktrees.clone()]),
            Err("volume indexing status unavailable"),
            CheckStatus::Pass,
            vec![],
        ),
        (
            "individual path and inherited exclusions",
            &daemon,
            excluded(),
            Err("volume indexing status unavailable"),
            CheckStatus::Pass,
            vec![],
        ),
        (
            "disabled volume",
            &daemon,
            Err("could not read Search Privacy exclusions"),
            Ok(Indexing::Disabled),
            CheckStatus::Pass,
            vec![],
        ),
        (
            "unknown volume",
            &daemon,
            Ok(vec![]),
            Err("volume indexing status unavailable"),
            CheckStatus::Skip,
            vec![],
        ),
        (
            "unknown Search Privacy settings",
            &daemon,
            Err("could not read Search Privacy exclusions"),
            Ok(Indexing::Active),
            CheckStatus::Skip,
            vec![],
        ),
        (
            "missing managed directory",
            &missing_dir,
            excluded(),
            Ok(Indexing::Active),
            CheckStatus::Skip,
            vec![],
        ),
        (
            "regular file as a managed directory",
            &invalid_dir,
            excluded(),
            Ok(Indexing::Active),
            CheckStatus::Skip,
            vec![],
        ),
        (
            "missing directory alongside confirmed indexing",
            &missing_dir,
            Ok(vec![]),
            Ok(Indexing::Active),
            CheckStatus::Warn,
            vec![&workspace, &git],
        ),
        (
            "older daemon missing the trash field",
            &older_daemon,
            excluded(),
            Ok(Indexing::Active),
            CheckStatus::Skip,
            vec![],
        ),
    ] {
        let mut volume_queries = 0;
        let result = probe(Some(status), |roots| {
            Ok(inspect_roots(roots, exclusions, |_| {
                volume_queries += 1;
                volume
            }))
        });
        assert_eq!(result.status, expected, "{case}");
        assert_eq!(result.name, "spotlight_indexing");
        assert!(!result.detail.contains(&*alias.to_string_lossy()), "{case}");
        assert!(volume_queries <= 1, "{case}");
        if expected == CheckStatus::Warn {
            let fix = result.remediation.as_deref().unwrap();
            assert!(fix.contains("System Settings → Spotlight → Search Privacy"));
            for path in [
                &workspace,
                &git,
                &trash,
                &caches,
                &worktrees,
                &repo_without_wt,
                &repo_symlink_wt,
            ] {
                assert_eq!(
                    fix.matches(&*path.to_string_lossy()).count(),
                    usize::from(warn_paths.contains(&path)),
                    "{case}",
                );
            }
        } else {
            assert_eq!(result.remediation, None, "{case}");
        }
        assert!(DoctorReport::from_checks(false, vec![result.clone()]).ok);
        assert_eq!(
            DoctorReport::from_checks(true, vec![result]).ok,
            expected != CheckStatus::Warn,
            "{case}"
        );
    }
}

#[test]
fn spotlight_probe_failure_preserves_strict_doctor() {
    let daemon = json!({"workspaces_dir": "/foreman/workspaces"});
    let result = probe(Some(&daemon), |_| Err("Spotlight probe timed out".into()));
    assert_eq!(result.status, CheckStatus::Skip);
    assert!(result.detail.contains("timed out"));
    assert!(DoctorReport::from_checks(true, vec![result]).ok);
}
