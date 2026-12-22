use foreman_protocol::{IssueRelationKind, MergeableLocal};
use foreman_store::PullMergeStatusUpdate;
use foreman_store::test_support::{
    TempStore, make_issue, make_pull, make_relation, make_repo_populated as make_repo,
};

#[tokio::test]
async fn repos_issues_and_pulls_crud_roundtrip() {
    let store = TempStore::open().unwrap();

    store.upsert_repo(make_repo("org/beta")).await.unwrap();
    store.upsert_repo(make_repo("org/alpha")).await.unwrap();
    let repos = store.list_repos().await.unwrap();
    assert_eq!(
        repos.iter().map(|r| r.repo.as_str()).collect::<Vec<_>>(),
        vec!["org/alpha", "org/beta"]
    );

    assert!(
        store
            .update_repo_etags(
                "org/alpha",
                Some(r#"W/"iss-2""#.to_owned()),
                Some(r#"W/"pr-2""#.to_owned()),
                1_700_000_500,
            )
            .await
            .unwrap()
    );
    assert!(
        !store
            .update_repo_etags("org/nonexistent", None, None, 1_700_000_500)
            .await
            .unwrap()
    );
    let alpha = store.get_repo("org/alpha").await.unwrap().unwrap();
    assert_eq!(alpha.etag_issues.as_deref(), Some(r#"W/"iss-2""#));
    assert_eq!(alpha.etag_pulls.as_deref(), Some(r#"W/"pr-2""#));
    assert_eq!(alpha.last_sync_at, Some(1_700_000_500));

    store
        .upsert_issues(vec![
            make_issue("org/alpha", 1, "open"),
            make_issue("org/alpha", 2, "closed"),
            make_issue("org/alpha", 3, "open"),
        ])
        .await
        .unwrap();
    assert_eq!(
        store
            .get_issue("org/alpha", 2)
            .await
            .unwrap()
            .unwrap()
            .state,
        "closed"
    );
    let open_issues = store.list_issues("org/alpha", Some("open")).await.unwrap();
    assert_eq!(
        open_issues.iter().map(|i| i.number).collect::<Vec<_>>(),
        vec![1, 3]
    );
    assert_eq!(store.list_issues("org/alpha", None).await.unwrap().len(), 3);

    let mut pull = make_pull("org/alpha", 42, "head-1", "base-1");
    pull.merge_base_sha = Some("mb-1".to_owned());
    pull.branch = "feat/42-store".to_owned();
    pull.auto_merge = true;
    pull.checks_json = r#"[{"name":"ci","conclusion":"success"}]"#.to_owned();
    pull.closing_issues = vec![1, 3];
    store.upsert_pull(pull.clone()).await.unwrap();
    assert_eq!(store.get_pull("org/alpha", 42).await.unwrap(), Some(pull));

    assert!(
        store
            .update_pull_merge_status(PullMergeStatusUpdate {
                repo: "org/alpha",
                pr: 42,
                mergeable: MergeableLocal::Conflicting,
                conflicting_files: Some(vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()]),
                merge_base_sha: None,
                updated_at: 1_700_000_200,
            })
            .await
            .unwrap()
    );
    assert!(
        !store
            .update_pull_merge_status(PullMergeStatusUpdate {
                repo: "org/alpha",
                pr: 999,
                mergeable: MergeableLocal::Clean,
                conflicting_files: None,
                merge_base_sha: None,
                updated_at: 1_700_000_200,
            })
            .await
            .unwrap()
    );
    let updated_pull = store.get_pull("org/alpha", 42).await.unwrap().unwrap();
    assert_eq!(updated_pull.mergeable_local, MergeableLocal::Conflicting);
    assert_eq!(
        updated_pull.conflicting_files,
        Some(vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()])
    );
    assert_eq!(updated_pull.updated_at, 1_700_000_200);

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn recursive_cte_descendants_handles_trees_diamonds_cycles_and_repo_isolation() {
    let store = TempStore::open().unwrap();
    store.upsert_repo(make_repo("org/one")).await.unwrap();
    store.upsert_repo(make_repo("org/two")).await.unwrap();

    let rels = |edges: &[(u64, u64, IssueRelationKind)]| {
        edges
            .iter()
            .map(|&(p, c, k)| make_relation(p, c, k))
            .collect()
    };
    let sub = IssueRelationKind::SubIssue;
    let blk = IssueRelationKind::BlockedBy;

    store
        .replace_issue_relations(
            "org/one",
            rels(&[
                (1, 2, sub),
                (1, 3, sub),
                (2, 4, sub),
                (2, 5, sub),
                (3, 5, sub),
                (3, 6, sub),
                (5, 7, sub),
                (1, 99, blk),
                (7, 98, blk),
            ]),
        )
        .await
        .unwrap();

    store
        .replace_issue_relations("org/two", rels(&[(1, 500, sub)]))
        .await
        .unwrap();

    assert_eq!(
        store.descendants_under("org/one", 1).await.unwrap(),
        vec![2, 3, 4, 5, 6, 7]
    );
    assert_eq!(
        store.descendants_under("org/one", 3).await.unwrap(),
        vec![5, 6, 7]
    );
    assert_eq!(
        store.descendants_under("org/two", 1).await.unwrap(),
        vec![500]
    );
    assert!(
        store
            .descendants_under("org/one", 7)
            .await
            .unwrap()
            .is_empty()
    );

    store
        .replace_issue_relations(
            "org/one",
            rels(&[
                (10, 11, sub),
                (11, 12, sub),
                (12, 10, sub),
                (20, 21, sub),
                (21, 22, sub),
                (22, 21, sub),
                (22, 23, sub),
                (30, 30, sub),
            ]),
        )
        .await
        .unwrap();

    assert_eq!(
        store.descendants_under("org/one", 10).await.unwrap(),
        vec![11, 12]
    );
    assert_eq!(
        store.descendants_under("org/one", 20).await.unwrap(),
        vec![21, 22, 23]
    );
    assert!(
        store
            .descendants_under("org/one", 30)
            .await
            .unwrap()
            .is_empty()
    );

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn recursive_cte_500_issue_tree_uses_covering_index() {
    let store = TempStore::open().unwrap();
    store.upsert_repo(make_repo("org/big")).await.unwrap();

    let relations: Vec<_> = (2..=500u64)
        .map(|child| make_relation(child / 2, child, IssueRelationKind::SubIssue))
        .collect();
    store
        .replace_issue_relations("org/big", relations)
        .await
        .unwrap();

    let plan: Vec<String> = store
        .read(|conn| {
            let mut stmt = conn.prepare(
                "EXPLAIN QUERY PLAN
                 WITH RECURSIVE subtree(issue_num) AS (
                     SELECT child_or_blocker
                     FROM issue_relations
                     WHERE repo = ?1 AND kind = 'sub_issue' AND parent_or_blocked = ?2
                     UNION
                     SELECT r.child_or_blocker
                     FROM subtree s
                     CROSS JOIN issue_relations r
                       ON r.repo = ?1 AND r.kind = 'sub_issue' AND r.parent_or_blocked = s.issue_num
                 )
                 SELECT issue_num FROM subtree WHERE issue_num != ?2 ORDER BY issue_num ASC",
            )?;
            let rows = stmt.query_map(["org/big", "1"], |row| row.get::<_, String>(3))?;
            let mut lines = Vec::new();
            for row in rows {
                lines.push(row?);
            }
            Ok(lines)
        })
        .await
        .unwrap();
    let covering_seeks = plan
        .iter()
        .filter(|line| {
            line.contains("COVERING INDEX idx_issue_relations_forward")
                && line.contains("parent_or_blocked=?")
        })
        .count();
    assert_eq!(
        covering_seeks, 2,
        "expected both setup and recursive step to seek idx_issue_relations_forward by parent_or_blocked=?, got: {plan:?}"
    );

    let all_descendants = store.descendants_under("org/big", 1).await.unwrap();
    let expected: Vec<u64> = (2..=500).collect();
    assert_eq!(all_descendants, expected);

    store.shutdown().await.unwrap();
}
