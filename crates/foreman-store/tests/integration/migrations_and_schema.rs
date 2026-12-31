use std::collections::BTreeSet;

use foreman_protocol::observability::GenerationRole;
use foreman_protocol::{
    HarnessKind, IssueRelationKind, LaneAccount, MergeableLocal, WorkflowFileGrant, WorkflowTier,
};
use foreman_store::lanes::LaneReservation;
use foreman_store::test_support::{
    TempStore, make_issue, make_pull, make_relation, make_repo as sample_repo, starting_lane,
};
use foreman_store::{
    AuthorityGrantRevokeRequest, AuthorityGrantUpdateRequest, BUILTIN_MIGRATIONS, LaneRetirement,
    LaneRoleSelection, Migration, PrFilesUpdate, PullRecord, SchemaProfile, Store, StoreConfig,
    StoreError, configure_writer_connection, run_migrations,
};
use rusqlite::{Connection, OpenFlags, params_from_iter};
use tempfile::tempdir;

#[tokio::test]
async fn pragmas_enforced_on_writer_and_readers_and_readers_are_query_only() {
    let store = TempStore::open_with_config(StoreConfig {
        reader_pool_size: 4,
        ..StoreConfig::default()
    })
    .unwrap();

    let writer_pragmas = store
        .write_conn(|conn| {
            let journal_mode: String = conn.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?;
            let synchronous: i64 = conn.query_row("PRAGMA synchronous;", [], |r| r.get(0))?;
            let foreign_keys: i64 = conn.query_row("PRAGMA foreign_keys;", [], |r| r.get(0))?;
            let busy_timeout: i64 = conn.query_row("PRAGMA busy_timeout;", [], |r| r.get(0))?;
            Ok((journal_mode, synchronous, foreign_keys, busy_timeout))
        })
        .await
        .unwrap();
    assert_eq!(writer_pragmas.0.to_ascii_lowercase(), "wal");
    assert_eq!(writer_pragmas.1, 1);
    assert_eq!(writer_pragmas.2, 1);
    assert_eq!(writer_pragmas.3, 5000);

    let reader_pragmas = store
        .read(|conn| {
            let journal_mode: String = conn.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?;
            let synchronous: i64 = conn.query_row("PRAGMA synchronous;", [], |r| r.get(0))?;
            let foreign_keys: i64 = conn.query_row("PRAGMA foreign_keys;", [], |r| r.get(0))?;
            let busy_timeout: i64 = conn.query_row("PRAGMA busy_timeout;", [], |r| r.get(0))?;
            let query_only: i64 = conn.query_row("PRAGMA query_only;", [], |r| r.get(0))?;
            Ok((
                journal_mode,
                synchronous,
                foreign_keys,
                busy_timeout,
                query_only,
            ))
        })
        .await
        .unwrap();
    assert_eq!(reader_pragmas.0.to_ascii_lowercase(), "wal");
    assert_eq!(reader_pragmas.1, 1);
    assert_eq!(reader_pragmas.2, 1);
    assert_eq!(reader_pragmas.3, 5000);
    assert_eq!(reader_pragmas.4, 1);

    let write_on_reader = store
        .read(|conn| {
            conn.execute(
                "INSERT INTO repos (repo, default_branch) VALUES ('org/bad', 'main')",
                [],
            )?;
            Ok(())
        })
        .await;
    assert!(matches!(write_on_reader, Err(StoreError::Sqlite(_))));

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn migrations_are_idempotent_across_restarts_and_support_extensions() {
    let store = TempStore::open_with_config(StoreConfig {
        initial_now_unix: Some(1_700_000_100),
        ..StoreConfig::default()
    })
    .unwrap();
    let applied = store.applied_migrations().await.unwrap();
    assert_eq!(applied.len(), BUILTIN_MIGRATIONS.len());
    assert_eq!(applied[0].version, 1);
    assert_eq!(applied[1].version, 2);
    assert_eq!(applied[2].version, 3);
    assert_eq!(applied[3].version, 4);
    assert!(applied.iter().all(|m| m.applied_at == 1_700_000_100));
    store.shutdown().await.unwrap();

    let reopened = Store::open_with_config(
        store.path(),
        StoreConfig {
            initial_now_unix: Some(1_700_000_999),
            ..StoreConfig::default()
        },
    )
    .unwrap();
    let applied_again = reopened.applied_migrations().await.unwrap();
    assert_eq!(applied_again, applied);
    reopened.shutdown().await.unwrap();

    let ext_migration = Migration::from_static(
        99,
        "0099_extension",
        "CREATE TABLE extension_probe (id TEXT PRIMARY KEY);",
    );
    let extended = Store::open_with_config(
        store.path(),
        StoreConfig {
            extra_migrations: vec![ext_migration],
            initial_now_unix: Some(1_700_001_500),
            ..StoreConfig::default()
        },
    )
    .unwrap();
    let applied_ext = extended.applied_migrations().await.unwrap();
    assert_eq!(applied_ext.len(), BUILTIN_MIGRATIONS.len() + 1);
    assert_eq!(applied_ext.last().unwrap().version, 99);
    assert_eq!(applied_ext.last().unwrap().applied_at, 1_700_001_500);
    extended.shutdown().await.unwrap();

    let downgrade = Store::open(store.path());
    assert!(matches!(
        downgrade,
        Err(StoreError::MigrationOrderInvalid { version: 99, .. })
    ));
}

#[test]
fn lanes_watch_queries_do_not_scan_the_lanes_table() {
    let mut conn = Connection::open_in_memory().unwrap();
    run_migrations(
        &mut conn,
        SchemaProfile::Foremand.builtin_migrations(),
        1_700_000_000,
    )
    .unwrap();
    let launch_failures = |scope: &str| {
        format!(
            "SELECT COUNT(*) OVER (), repo, issue, ended_at, exit_cause FROM lanes
             WHERE state = 'retired' AND retirement = ?1 AND ended_at BETWEEN ?2 AND ?3
               {scope}
               AND COALESCE(exit_cause, '') NOT IN (
                   'stop', 'stopped', 'kill', 'killed', 'retire', 'retired',
                   'daemon_shutdown', 'daemon_restart_before_spawn'
               )
             ORDER BY ended_at DESC, attempt_id DESC LIMIT 1"
        )
    };
    for (name, sql) in [
        ("global launch failures", launch_failures("")),
        (
            "repository launch failures",
            launch_failures("AND repo = ?4"),
        ),
        (
            "recent durations",
            "SELECT ended_at - started_at FROM lanes
             WHERE repo = ?1 AND state IN ('exited', 'merged')
               AND started_at BETWEEN ?2 AND ?3 AND ended_at - started_at >= 60
               AND ended_at <= ?3
             ORDER BY started_at DESC, attempt_id DESC LIMIT ?4"
                .to_owned(),
        ),
        (
            "active lanes",
            "SELECT * FROM lanes WHERE state IN (?1, ?2, ?3, ?4)
             ORDER BY started_at ASC, attempt_id ASC"
                .to_owned(),
        ),
    ] {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let args = params_from_iter(std::iter::repeat_n(0, stmt.parameter_count()));
        let plan = stmt
            .query_map(args, |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            plan.iter().any(|step| step.starts_with("SEARCH lanes "))
                && plan.iter().all(|step| !step.starts_with("SCAN lanes")),
            "{name}: {plan:?}"
        );
    }
}

#[test]
fn migration_rolls_back_atomically_on_bad_sql() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("rollback.sqlite");
    let mut conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
    .unwrap();
    configure_writer_connection(&conn).unwrap();

    let applied = run_migrations(&mut conn, BUILTIN_MIGRATIONS, 1_700_000_000).unwrap();
    assert_eq!(applied.len(), BUILTIN_MIGRATIONS.len());

    let mut with_bad = BUILTIN_MIGRATIONS.to_vec();
    with_bad.push(Migration::owned(
        99,
        "0099_broken",
        "CREATE TABLE should_not_persist (id INTEGER PRIMARY KEY); THIS IS INVALID SQL;",
    ));

    let err = run_migrations(&mut conn, &with_bad, 1_700_000_010).unwrap_err();
    assert!(matches!(
        err,
        StoreError::MigrationFailed { version: 99, .. }
    ));

    let table_exists: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'should_not_persist'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(table_exists, 0);

    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM _schema_migrations", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, BUILTIN_MIGRATIONS.len() as i64);
}

#[tokio::test]
async fn migration_checksum_and_name_tampering_fail_closed() {
    let store = TempStore::open().unwrap();

    store
        .write_tx(|tx| {
            tx.execute(
                "UPDATE _schema_migrations SET checksum = 'deadbeef' WHERE version = 2",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    store.shutdown().await.unwrap();

    let err = Store::open(store.path()).unwrap_err();
    assert!(matches!(
        err,
        StoreError::MigrationChecksumMismatch { version: 2, .. }
    ));

    let mut conn = Connection::open(store.path()).unwrap();
    configure_writer_connection(&conn).unwrap();
    conn.execute(
        "UPDATE _schema_migrations SET checksum = ?1, name = '0002_wrong_name' WHERE version = 2",
        [BUILTIN_MIGRATIONS[1].checksum()],
    )
    .unwrap();

    let err = run_migrations(&mut conn, BUILTIN_MIGRATIONS, 1_700_000_050).unwrap_err();
    assert!(matches!(
        err,
        StoreError::MigrationNameMismatch { version: 2, .. }
    ));
}

#[tokio::test]
async fn migration_0009_classifies_existing_retired_lanes_by_how_they_ended() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("lane-retirement.sqlite");
    let without = Some(LaneRetirement::WithoutProcess);
    let closed = Some(LaneRetirement::Closed);
    struct Case {
        attempt_id: &'static str,
        state: &'static str,
        capability_id: Option<&'static str>,
        exit_cause: Option<&'static str>,
        expected: Option<LaneRetirement>,
    }
    let rows = [
        Case {
            attempt_id: "launch-mint",
            state: "retired",
            capability_id: None,
            exit_cause: Some("capability_mint_failed: x"),
            expected: without,
        },
        Case {
            attempt_id: "launch-provision",
            state: "retired",
            capability_id: None,
            exit_cause: Some("workspace_provision_failed: x"),
            expected: without,
        },
        Case {
            attempt_id: "ran-then-resume-mint",
            state: "retired",
            capability_id: Some("cap"),
            exit_cause: Some("capability_mint_failed: x"),
            expected: closed,
        },
        Case {
            attempt_id: "spawn-before-process",
            state: "retired",
            capability_id: Some("cap"),
            exit_cause: Some("spawn_failed: x"),
            expected: closed,
        },
        Case {
            attempt_id: "spawn-after-process",
            state: "retired",
            capability_id: Some("cap"),
            exit_cause: Some("spawn_failed: killed"),
            expected: closed,
        },
        Case {
            attempt_id: "operator",
            state: "retired",
            capability_id: Some("cap"),
            exit_cause: Some("exit code 1"),
            expected: closed,
        },
        Case {
            attempt_id: "no-cause",
            state: "retired",
            capability_id: None,
            exit_cause: None,
            expected: closed,
        },
        Case {
            attempt_id: "near-miss",
            state: "retired",
            capability_id: None,
            exit_cause: Some("resume_spawn_failed: x"),
            expected: closed,
        },
        Case {
            attempt_id: "charged",
            state: "exited",
            capability_id: None,
            exit_cause: Some("capability_mint_failed: x"),
            expected: None,
        },
    ];
    {
        let mut conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )
        .unwrap();
        configure_writer_connection(&conn).unwrap();
        run_migrations(&mut conn, &BUILTIN_MIGRATIONS[..8], 1_700_000_000).unwrap();
        conn.execute(
            "INSERT INTO repos (repo, default_branch) VALUES ('org/app', 'main')",
            [],
        )
        .unwrap();
        for (num, row) in (1..).zip(&rows) {
            conn.execute(
                "INSERT INTO lanes (attempt_id, repo, issue, attempt_num, state, route, account,
                                    capability_id, exit_cause, started_at, ended_at)
                 VALUES (?1, 'org/app', 7, ?2, ?3, 'r', 'primary', ?4, ?5, 100, 200)",
                rusqlite::params![
                    row.attempt_id,
                    num,
                    row.state,
                    row.capability_id,
                    row.exit_cause
                ],
            )
            .unwrap();
        }
    }

    let store = Store::open(&db_path).unwrap();
    let lanes = store.list_lanes_for_issue("org/app", 7).await.unwrap();
    let got: Vec<(&str, Option<LaneRetirement>)> = lanes
        .iter()
        .map(|l| (l.attempt_id.as_str(), l.retirement))
        .collect();
    let want: Vec<(&str, Option<LaneRetirement>)> = rows
        .iter()
        .map(|row| (row.attempt_id, row.expected))
        .collect();
    assert_eq!(got, want);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn migration_0010_treats_existing_lanes_as_possibly_spawned() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("lane-spawn.sqlite");
    {
        let mut conn = Connection::open(&db_path).unwrap();
        configure_writer_connection(&conn).unwrap();
        run_migrations(&mut conn, &BUILTIN_MIGRATIONS[..9], 1_700_000_000).unwrap();
        conn.execute(
            "INSERT INTO repos (repo, default_branch) VALUES ('org/app', 'main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO lanes (attempt_id, repo, issue, attempt_num, state, route, account, started_at)
             VALUES ('left-starting', 'org/app', 7, 1, 'starting', 'r', 'primary', 100)",
            [],
        )
        .unwrap();
    }
    let store = Store::open(&db_path).unwrap();
    let lane = store.get_lane("left-starting").await.unwrap().unwrap();
    assert!(lane.spawn_attempted);
    assert_eq!((lane.token_sha256, lane.token_exp_unix), (None, None));
    store
        .write_conn(|conn| {
            conn.execute_batch(
                "PRAGMA ignore_check_constraints = ON;
                 UPDATE lanes SET spawn_attempted = 2 WHERE attempt_id = 'left-starting';
                 PRAGMA ignore_check_constraints = OFF;",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(matches!(
        store.get_lane("left-starting").await,
        Err(StoreError::InvalidValue {
            field: "lanes.spawn_attempted",
            ..
        })
    ));
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn lane_configuration_survives_schema_upgrade_and_reservation() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("lanes.sqlite");
    let profile = SchemaProfile::Foremand;
    {
        let mut conn = Connection::open(&db_path).unwrap();
        configure_writer_connection(&conn).unwrap();
        let migrations = profile.builtin_migrations();
        let cutoff = migrations.partition_point(|migration| migration.version <= 11);
        run_migrations(&mut conn, &migrations[..cutoff], 100).unwrap();
        assert_eq!(
            foreman_store::list_applied_migrations(&conn)
                .unwrap()
                .last()
                .unwrap()
                .version,
            11,
        );
        conn.execute(
            "INSERT INTO repos (repo, default_branch) VALUES ('org/app', 'main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO lanes (attempt_id, repo, issue, attempt_num, state, route, account, started_at)
             VALUES ('legacy', 'org/app', 7, 1, 'exited', 'default', 'primary', 100)",
            [],
        )
        .unwrap();
    }
    let store = Store::open_with_config(
        &db_path,
        StoreConfig::default().with_schema_profile(profile),
    )
    .unwrap();
    let implementer = LaneRoleSelection {
        harness: HarnessKind::Codex,
        model: None,
        effort: None,
    };
    let designer = LaneRoleSelection {
        harness: HarnessKind::Claude,
        model: Some("sonnet".to_owned()),
        effort: Some("low".to_owned()),
    };
    let reserved = store
        .reserve_lanes_atomic(
            "org/app",
            vec![LaneReservation {
                attempt_id: "implement".to_owned(),
                issue: 8,
                route: "default".to_owned(),
                account: LaneAccount::Primary,
                role: Some(GenerationRole::Implementer),
                skill: Some("pair:implement".to_owned()),
                role_selection: Some(implementer.clone()),
                workspace_path: None,
                capability_id: None,
                started_at: 101,
                workflow_grants: Vec::new(),
            }],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reserved[0].skill.as_deref(), Some("pair:implement"));
    assert_eq!(reserved[0].role_selection.as_ref(), Some(&implementer));
    let mut design = starting_lane("design", "org/app", 9, 1);
    design.skill = Some("pair:design".to_owned());
    design.role_selection = Some(designer.clone());
    store.insert_lane(design).await.unwrap();

    let rows = store.list_lanes_for_repo("org/app").await.unwrap();
    let actual: Vec<_> = rows
        .iter()
        .map(|lane| {
            (
                lane.attempt_id.as_str(),
                lane.skill.as_deref(),
                lane.role_selection.as_ref(),
            )
        })
        .collect();
    assert_eq!(
        actual,
        [
            ("legacy", None, None),
            ("implement", Some("pair:implement"), Some(&implementer)),
            ("design", Some("pair:design"), Some(&designer)),
        ],
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn lane_workflow_grants_survive_upgrade_and_reopen_and_fail_closed_when_corrupt() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("lane-grants.sqlite");
    {
        let mut conn = Connection::open(&db_path).unwrap();
        configure_writer_connection(&conn).unwrap();
        let cutoff = BUILTIN_MIGRATIONS.partition_point(|migration| migration.version <= 24);
        run_migrations(&mut conn, &BUILTIN_MIGRATIONS[..cutoff], 100).unwrap();
        conn.execute_batch(
            "INSERT INTO repos (repo, default_branch) VALUES ('org/app', 'main');
             INSERT INTO lanes (attempt_id, repo, issue, attempt_num, state, route, account, started_at)
             VALUES ('legacy', 'org/app', 7, 1, 'exited', 'default', 'primary', 100);",
        )
        .unwrap();
    }
    let grant = |name: &str, tier| WorkflowFileGrant {
        path: format!(".github/workflows/{name}"),
        tier,
    };
    let ci = grant("ci.yml", WorkflowTier::Tier1SafeCi);
    let tracker = grant("tracker.yaml", WorkflowTier::Tier2PrOnly);
    let granted = vec![ci.clone(), tracker.clone()];
    let reservation = |attempt_id: &str, issue, workflow_grants| LaneReservation {
        attempt_id: attempt_id.to_owned(),
        issue,
        route: "default".to_owned(),
        account: LaneAccount::Primary,
        role: None,
        skill: None,
        role_selection: None,
        workspace_path: None,
        capability_id: None,
        started_at: 101,
        workflow_grants,
    };

    let store = Store::open(&db_path).unwrap();
    let legacy = store.get_lane("legacy").await.unwrap().unwrap();
    assert_eq!(legacy.workflow_grants, []);
    let reserved = store
        .reserve_lanes_atomic(
            "org/app",
            vec![
                reservation("reserved", 8, vec![tracker, ci.clone()]),
                reservation("ordinary", 9, Vec::new()),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reserved[0].workflow_grants, granted);
    let mut inserted = starting_lane("inserted", "org/app", 10, 1);
    inserted.workflow_grants = granted.clone();
    store.insert_lane(inserted).await.unwrap();
    let refused = store
        .reserve_lanes_atomic(
            "org/app",
            vec![reservation("duplicate", 11, vec![ci.clone(), ci])],
        )
        .await;
    assert!(matches!(
        refused,
        Err(StoreError::InvalidValue {
            field: "lanes.workflow_grants_json",
            ..
        })
    ));
    assert_eq!(store.get_lane("duplicate").await.unwrap(), None);
    store.shutdown().await.unwrap();

    let store = Store::open(&db_path).unwrap();
    for (attempt_id, expected) in [
        ("legacy", &[][..]),
        ("reserved", &granted),
        ("ordinary", &[]),
        ("inserted", &granted),
    ] {
        let lane = store.get_lane(attempt_id).await.unwrap().unwrap();
        assert_eq!(lane.workflow_grants, expected, "{attempt_id}");
        let is_null: bool = store
            .read(move |conn| {
                Ok(conn.query_row(
                    "SELECT workflow_grants_json IS NULL FROM lanes WHERE attempt_id = ?1",
                    [attempt_id],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(is_null, expected.is_empty(), "{attempt_id}");
    }

    for (stored, readable) in [
        (None, true),
        (Some("[]"), true),
        (Some(""), false),
        (Some(" "), false),
        (Some("not json"), false),
        (Some("null"), false),
        (Some("{}"), false),
        (
            Some(r#"[[".github/workflows/ci.yml","tier1_safe_ci"]]"#),
            false,
        ),
        (Some(r#"[{"path":".github/workflows/ci.yml"}]"#), false),
        (
            Some(r#"[{"path":".github/workflows/ci.yml","tier":"tier3"}]"#),
            false,
        ),
        (
            Some(r#"[{"path":".github/workflows/../ci.yml","tier":"tier1_safe_ci"}]"#),
            false,
        ),
        (
            Some(r#"[{"path":".github/workflows/ci.yml","tier":"tier1_safe_ci","extra":1}]"#),
            false,
        ),
    ] {
        store
            .write_conn(move |conn| {
                conn.execute(
                    "UPDATE lanes SET workflow_grants_json = ?1 WHERE attempt_id = 'reserved'",
                    [stored],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        match store.get_lane("reserved").await {
            Ok(lane) => {
                assert!(readable, "{stored:?}");
                assert_eq!(lane.unwrap().workflow_grants, []);
            }
            Err(StoreError::InvalidValue { field, .. }) => {
                assert!(!readable, "{stored:?}");
                assert_eq!(field, "lanes.workflow_grants_json");
            }
            Err(error) => panic!("{stored:?}: {error:?}"),
        }
    }
    store.shutdown().await.unwrap();

    let mut conn = Connection::open(&db_path).unwrap();
    let cutoff = BUILTIN_MIGRATIONS.partition_point(|migration| migration.version <= 24);
    assert!(matches!(
        run_migrations(&mut conn, &BUILTIN_MIGRATIONS[..cutoff], 200),
        Err(StoreError::MigrationOrderInvalid { version: 25, .. })
    ));
}

#[tokio::test]
async fn migration_0019_keeps_existing_lanes_without_inventing_generations() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    {
        let mut conn = Connection::open(&db_path).unwrap();
        configure_writer_connection(&conn).unwrap();
        let migrations = SchemaProfile::Foremand.builtin_migrations();
        let cutoff = migrations.partition_point(|migration| migration.version <= 18);
        run_migrations(&mut conn, &migrations[..cutoff], 100).unwrap();
        conn.execute_batch(
            "INSERT INTO repos (repo, default_branch) VALUES ('org/app', 'main');
             INSERT INTO lanes (attempt_id, repo, issue, attempt_num, state, route, account,
                                started_at, pid, start_time_ns, role_harness, role_model)
             VALUES ('legacy', 'org/app', 7, 1, 'running', 'default', 'primary', 100, 42, 77,
                     'claude', 'opus');
             INSERT INTO departing_lane_processes (attempt_id, port_base, pid, start_time_ns)
             VALUES ('legacy', 51000, 41, 76);",
        )
        .unwrap();
    }
    let store = Store::open_with_config(
        &db_path,
        StoreConfig::default().with_schema_profile(SchemaProfile::Foremand),
    )
    .unwrap();
    let (lane, items) = store
        .lane_detail("legacy", None, 10)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((lane.role, lane.last_start_failure_stage), (None, None));
    assert!(items.is_empty());
    let departing = store.list_departing_lane_processes().await.unwrap();
    assert_eq!(departing[0].1.generation, None);
    let process = store.generation_of_process("legacy", 42, Some(77)).await;
    assert_eq!(process.unwrap(), None);
    let next: i64 = store
        .read(|conn| Ok(conn.query_row("SELECT next_generation FROM lanes", [], |r| r.get(0))?))
        .await
        .unwrap();
    assert_eq!(next, 1);
    let kept = store.get_lane("legacy").await.unwrap().unwrap();
    assert_eq!(kept.role_selection.unwrap().model.as_deref(), Some("opus"));
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn later_migrations_leave_new_facts_of_existing_generations_unknown() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    {
        let mut conn = Connection::open(&db_path).unwrap();
        configure_writer_connection(&conn).unwrap();
        let migrations = SchemaProfile::Foremand.builtin_migrations();
        let cutoff = migrations.partition_point(|migration| migration.version <= 19);
        run_migrations(&mut conn, &migrations[..cutoff], 100).unwrap();
        conn.execute_batch(
            "INSERT INTO repos (repo, default_branch) VALUES ('org/app', 'main');
             INSERT INTO lanes (attempt_id, repo, issue, attempt_num, state, route, account,
                                started_at)
             VALUES ('legacy', 'org/app', 7, 1, 'exited', 'default', 'primary', 100);
             INSERT INTO lane_generations (attempt_id, generation, route, account, pid,
                                           started_at_ms, duration_ms, exit_code, capture_status)
             VALUES ('legacy', 1, 'primary', 'primary', 42, 100000, 5, 'zero', 'complete');",
        )
        .unwrap();
    }
    let store = Store::open_with_config(
        &db_path,
        StoreConfig::default().with_schema_profile(SchemaProfile::Foremand),
    )
    .unwrap();
    let (_, items) = store
        .lane_detail("legacy", None, 10)
        .await
        .unwrap()
        .unwrap();
    let [foreman_store::LaneDetailItem::Generation(row)] = items.as_slice() else {
        panic!("{items:?}");
    };
    assert_eq!((row.duration_ms, row.auto_compact_tokens), (Some(5), None));
    assert_eq!(row.provider, None);
    assert_eq!(row.metrics, Default::default());
    let attempts = store.list_refine_attempts((None, None), i64::MAX, None, 1);
    assert_eq!(attempts.await.unwrap(), []);
    let reviews = store.list_closure_reviews((None, None), i64::MAX, None, 1);
    assert_eq!(reviews.await.unwrap(), []);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn migration_0016_preserves_pr_runs_when_adding_default_branch_outcomes() {
    for (profile, version, latest) in [(SchemaProfile::Qad, 4, 20), (SchemaProfile::Full, 15, 25)] {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("qad.db");
        {
            let mut conn = Connection::open(&db_path).unwrap();
            configure_writer_connection(&conn).unwrap();
            let migrations = profile.builtin_migrations();
            let cutoff = migrations.partition_point(|migration| migration.version <= version);
            run_migrations(&mut conn, &migrations[..cutoff], 100).unwrap();
            conn.execute(
                "INSERT INTO qa_runs (
                     run_id, repo, pr, head_sha, base_sha, review_id, stable_id, run_name,
                     viewport_key, dep_manifest_hash, recipe_revision, actual_screenshot_sha256,
                     stage, verdict, started_at
                 ) VALUES (
                     'legacy', 'org/app', 7, 'head', 'base', 'review', 'stable', 'screen',
                     'desktop', 'manifest', 'revision', 'screenshot', 'done', 'passed', 100
                 )",
                [],
            )
            .unwrap();
        }
        let store = Store::open_with_config(
            &db_path,
            StoreConfig::default().with_schema_profile(profile),
        )
        .unwrap();
        let existing = store
            .list_qa_runs_for_pr_head("org/app", 7, "head")
            .await
            .unwrap();
        assert_eq!(existing.len(), 1);
        assert_eq!(existing[0].run_id, "legacy");
        let default_runs: i64 = store
            .read(|conn| {
                Ok(conn.query_row("SELECT COUNT(*) FROM qa_default_runs", [], |row| row.get(0))?)
            })
            .await
            .unwrap();
        assert_eq!(default_runs, 0);
        assert_eq!(
            store
                .applied_migrations()
                .await
                .unwrap()
                .last()
                .unwrap()
                .version,
            latest
        );
        store.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn foreign_keys_and_check_constraints_are_enforced() {
    let store = TempStore::open().unwrap();

    let fk_err = store
        .upsert_issue(make_issue("org/missing", 1, "open"))
        .await;
    assert!(matches!(fk_err, Err(StoreError::Sqlite(_))));

    store.upsert_repo(sample_repo("org/app")).await.unwrap();
    store
        .upsert_issue(make_issue("org/app", 10, "open"))
        .await
        .unwrap();
    store
        .upsert_issue_relation(
            "org/app",
            make_relation(10, 11, IssueRelationKind::SubIssue),
        )
        .await
        .unwrap();
    let mut pr = make_pull("org/app", 50, "head", "base");
    pr.auto_merge = true;
    pr.mergeable_local = MergeableLocal::Clean;
    pr.closing_issues = vec![10];
    store.upsert_pull(pr).await.unwrap();
    store
        .insert_lane(starting_lane("att-1", "org/app", 10, 1))
        .await
        .unwrap();

    let invalid_statements = [
        (
            "invalid lanes.state",
            "INSERT INTO lanes (attempt_id, repo, issue, attempt_num, state, route, account, started_at)
             VALUES ('bad-1', 'org/app', 10, 2, 'bogus_state', 'r', 'primary', 100)",
        ),
        (
            "invalid lanes.retirement",
            "INSERT INTO lanes (attempt_id, repo, issue, attempt_num, state, route, account, started_at, retirement)
             VALUES ('bad-3', 'org/app', 10, 2, 'retired', 'r', 'primary', 100, 'unknown')",
        ),
        (
            "invalid lanes.spawn_attempted",
            "INSERT INTO lanes (attempt_id, repo, issue, attempt_num, state, route, account, started_at, spawn_attempted)
             VALUES ('bad-4', 'org/app', 10, 2, 'starting', 'r', 'primary', 100, 2)",
        ),
        (
            "invalid lanes.account",
            "INSERT INTO lanes (attempt_id, repo, issue, attempt_num, state, route, account, started_at)
             VALUES ('bad-2', 'org/app', 10, 2, 'starting', 'r', 'root', 100)",
        ),
        (
            "invalid pulls.mergeable_local",
            "INSERT INTO pulls (repo, number, head_sha, base_sha, branch, state, draft, auto_merge, mergeable_local, updated_at)
             VALUES ('org/app', 99, 'h', 'b', 'br', 'open', 0, 0, 'maybe', 100)",
        ),
        (
            "invalid pulls.draft",
            "INSERT INTO pulls (repo, number, head_sha, base_sha, branch, state, draft, auto_merge, mergeable_local, updated_at)
             VALUES ('org/app', 99, 'h', 'b', 'br', 'open', 2, 0, 'clean', 100)",
        ),
        (
            "invalid issue_relations.kind",
            "INSERT INTO issue_relations (repo, parent_or_blocked, child_or_blocker, kind)
             VALUES ('org/app', 10, 12, 'depends_on')",
        ),
        (
            "invalid notices.acknowledged",
            "INSERT INTO notices (notice_id, repo, kind, message, acknowledged, created_at, updated_at)
             VALUES ('n-bad', 'org/app', 'info', 'msg', 5, 100, 100)",
        ),
        (
            "invalid alerts.lifecycle",
            "INSERT INTO alerts (fingerprint, repo, lifecycle, kind, commit_sha, checks_json, created_at, updated_at)
             VALUES ('fp-1', 'org/app', 'ci', 'source', 'abc', '[]', 100, 100)",
        ),
        (
            "invalid alerts.kind",
            "INSERT INTO alerts (fingerprint, repo, lifecycle, kind, commit_sha, checks_json, created_at, updated_at)
             VALUES ('fp-2', 'org/app', 'health', 'network', 'abc', '[]', 100, 100)",
        ),
    ];

    for (label, sql) in invalid_statements {
        let sql = sql.to_owned();
        let res = store
            .write_tx(move |tx| {
                tx.execute(&sql, [])?;
                Ok(())
            })
            .await;
        assert!(
            matches!(res, Err(StoreError::Sqlite(_))),
            "expected CHECK constraint error for {label}"
        );
    }

    remove_repo_row(&store, "org/app").await;
    assert!(store.list_issues("org/app", None).await.unwrap().is_empty());
    assert!(
        store
            .list_issue_relations("org/app", None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(store.list_pulls("org/app", None).await.unwrap().is_empty());
    assert!(store.get_lane("att-1").await.unwrap().is_none());

    store.shutdown().await.unwrap();
}

#[test]
fn memory_path_is_rejected_for_wal_store() {
    let err = Store::open(":memory:").unwrap_err();
    assert!(matches!(
        err,
        StoreError::InvalidValue { field: "path", .. }
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn unix_store_enforces_owner_only_permissions_and_rejects_symlinks() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};

    let dir = tempdir().unwrap();
    let state_parent = dir.path().join("state").join("nested");
    let db_path = state_parent.join("foreman.sqlite");
    let wal_path = state_parent.join("foreman.sqlite-wal");
    let shm_path = state_parent.join("foreman.sqlite-shm");

    let store = Store::open(&db_path).unwrap();
    store.upsert_repo(sample_repo("org/perms")).await.unwrap();

    let outer_mode = std::fs::metadata(dir.path().join("state")).unwrap().mode() & 0o777;
    let inner_mode = std::fs::metadata(&state_parent).unwrap().mode() & 0o777;
    assert_eq!(outer_mode, 0o700, "created ancestor dir must be 0700");
    assert_eq!(inner_mode, 0o700, "created parent dir must be 0700");

    let db_mode = std::fs::symlink_metadata(&db_path).unwrap().mode() & 0o777;
    assert_eq!(
        db_mode & 0o077,
        0,
        "DB file must be owner-only, got {db_mode:o}"
    );
    assert_eq!(db_mode, 0o600);

    let wal_mode = std::fs::symlink_metadata(&wal_path).unwrap().mode() & 0o777;
    assert_eq!(
        wal_mode & 0o077,
        0,
        "-wal file must be owner-only, got {wal_mode:o}"
    );

    if shm_path.exists() {
        let shm_mode = std::fs::symlink_metadata(&shm_path).unwrap().mode() & 0o777;
        assert_eq!(
            shm_mode & 0o077,
            0,
            "-shm file must be owner-only, got {shm_mode:o}"
        );
    }
    store.shutdown().await.unwrap();

    std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    if wal_path.exists() {
        std::fs::set_permissions(&wal_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    assert_eq!(
        std::fs::symlink_metadata(&db_path).unwrap().mode() & 0o777,
        0o644
    );

    let reopened = Store::open(&db_path).unwrap();
    assert_eq!(
        std::fs::symlink_metadata(&db_path).unwrap().mode() & 0o777,
        0o600
    );
    if wal_path.exists() {
        assert_eq!(
            std::fs::symlink_metadata(&wal_path).unwrap().mode() & 0o077,
            0
        );
    }
    reopened.shutdown().await.unwrap();

    let symlink_db = dir.path().join("linked.sqlite");
    symlink(&db_path, &symlink_db).unwrap();
    let err = Store::open(&symlink_db).unwrap_err();
    assert!(matches!(
        err,
        StoreError::InvalidValue { field: "path", .. }
    ));

    let sidecar_target = dir.path().join("decoy-wal");
    std::fs::write(&sidecar_target, b"").unwrap();
    let db_with_linked_wal = dir.path().join("sidecar.sqlite");
    symlink(&sidecar_target, dir.path().join("sidecar.sqlite-wal")).unwrap();
    let err = Store::open(&db_with_linked_wal).unwrap_err();
    assert!(matches!(
        err,
        StoreError::InvalidValue { field: "path", .. }
    ));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn opening_second_store_on_active_db_preserves_locks_integrity_and_0600_mode() {
    use std::os::unix::fs::MetadataExt as _;

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("active.sqlite");
    let wal_path = dir.path().join("active.sqlite-wal");
    let shm_path = dir.path().join("active.sqlite-shm");

    let store1 = Store::open(&db_path).unwrap();
    store1
        .upsert_repo(sample_repo("org/initial"))
        .await
        .unwrap();

    // Hold an active BEGIN IMMEDIATE write transaction on store1 while opening a second
    // Store instance in the same process. Because Store::open does not open/close any
    // non-SQLite fd on existing DB/-wal/-shm files, store1's POSIX fcntl lock is preserved.
    let (tx_entered_tx, tx_entered_rx) = tokio::sync::oneshot::channel();
    let (tx_release_tx, tx_release_rx) = std::sync::mpsc::channel::<()>();
    let active_tx = {
        let s1 = store1.clone();
        tokio::spawn(async move {
            s1.write_tx(move |tx| {
                tx.execute(
                    "INSERT INTO repos (repo, default_branch) VALUES ('org/from-store1', 'main')",
                    [],
                )?;
                let _ = tx_entered_tx.send(());
                let _ = tx_release_rx.recv();
                Ok(())
            })
            .await
        })
    };
    tx_entered_rx.await.unwrap();

    let open_path = db_path.clone();
    let store2_task = tokio::task::spawn_blocking(move || Store::open(&open_path));

    tx_release_tx.send(()).unwrap();
    active_tx.await.unwrap().unwrap();
    let store2 = store2_task.await.unwrap().unwrap();

    assert!(store2.get_repo("org/from-store1").await.unwrap().is_some());
    store2
        .upsert_repo(sample_repo("org/from-store2"))
        .await
        .unwrap();
    assert!(store1.get_repo("org/from-store2").await.unwrap().is_some());

    assert_eq!(
        std::fs::symlink_metadata(&db_path).unwrap().mode() & 0o777,
        0o600
    );
    if wal_path.exists() {
        assert_eq!(
            std::fs::symlink_metadata(&wal_path).unwrap().mode() & 0o077,
            0
        );
    }
    if shm_path.exists() {
        assert_eq!(
            std::fs::symlink_metadata(&shm_path).unwrap().mode() & 0o077,
            0
        );
    }

    store2.shutdown().await.unwrap();
    store1.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_store_open_serializes_initial_migrations_cleanly() {
    use std::sync::{Arc, Barrier};

    const NUM_OPENERS: usize = 8;

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("raced-init.sqlite");
    let barrier = Arc::new(Barrier::new(NUM_OPENERS));

    let mut handles = Vec::with_capacity(NUM_OPENERS);
    for _ in 0..NUM_OPENERS {
        let path = db_path.clone();
        let b = Arc::clone(&barrier);
        handles.push(tokio::task::spawn_blocking(move || {
            b.wait();
            Store::open_with_config(
                &path,
                StoreConfig {
                    reader_pool_size: 2,
                    initial_now_unix: Some(1_700_000_000),
                    ..StoreConfig::default()
                },
            )
        }));
    }

    let mut stores = Vec::with_capacity(NUM_OPENERS);
    for handle in handles {
        let store = handle
            .await
            .unwrap()
            .expect("concurrent Store::open must succeed");
        stores.push(store);
    }

    for store in &stores {
        let applied = store.applied_migrations().await.unwrap();
        assert_eq!(applied.len(), BUILTIN_MIGRATIONS.len());
    }

    for store in stores {
        store.shutdown().await.unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn unix_store_rejects_untrusted_parent_directories() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let dir = tempdir().unwrap();

    let group_writable = dir.path().join("group-writable");
    std::fs::create_dir(&group_writable).unwrap();
    std::fs::set_permissions(&group_writable, std::fs::Permissions::from_mode(0o770)).unwrap();
    let err = Store::open(group_writable.join("db.sqlite")).unwrap_err();
    assert!(matches!(
        err,
        StoreError::InvalidValue { field: "path", .. }
    ));

    let world_writable = dir.path().join("world-writable");
    std::fs::create_dir(&world_writable).unwrap();
    std::fs::set_permissions(&world_writable, std::fs::Permissions::from_mode(0o777)).unwrap();
    let err = Store::open(world_writable.join("db.sqlite")).unwrap_err();
    assert!(matches!(
        err,
        StoreError::InvalidValue { field: "path", .. }
    ));

    let real_parent = dir.path().join("real-parent");
    std::fs::create_dir(&real_parent).unwrap();
    std::fs::set_permissions(&real_parent, std::fs::Permissions::from_mode(0o700)).unwrap();
    let symlink_parent = dir.path().join("symlink-parent");
    symlink(&real_parent, &symlink_parent).unwrap();
    let err = Store::open(symlink_parent.join("db.sqlite")).unwrap_err();
    assert!(matches!(
        err,
        StoreError::InvalidValue { field: "path", .. }
    ));

    let outer = dir.path().join("outer-shared");
    let inner = outer.join("inner-private");
    std::fs::create_dir(&outer).unwrap();
    std::fs::set_permissions(&outer, std::fs::Permissions::from_mode(0o770)).unwrap();
    std::fs::create_dir(&inner).unwrap();
    std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o700)).unwrap();
    let err = Store::open(inner.join("db.sqlite")).unwrap_err();
    assert!(matches!(
        err,
        StoreError::InvalidValue { field: "path", .. }
    ));

    let store = Store::open(real_parent.join("db.sqlite")).unwrap();
    store.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relative_db_path_resolves_to_absolute_for_lazy_readers() {
    use std::path::{Component, PathBuf};
    use std::sync::{Arc, Barrier};

    let dir = tempdir().unwrap();
    let target_dir = std::fs::canonicalize(dir.path()).unwrap();
    let cwd = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();

    // Build a genuine relative path from `cwd` to `target_dir/rel.sqlite` without
    // mutating process-wide current_dir (so parallel tests never race).
    let cwd_comps: Vec<Component<'_>> = cwd.components().collect();
    let target_comps: Vec<Component<'_>> = target_dir.components().collect();
    let common = cwd_comps
        .iter()
        .zip(target_comps.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut rel_path = PathBuf::new();
    for _ in common..cwd_comps.len() {
        rel_path.push("..");
    }
    for comp in &target_comps[common..] {
        rel_path.push(comp.as_os_str());
    }
    rel_path.push("rel.sqlite");
    assert!(!rel_path.is_absolute());

    let store = Store::open_with_config(
        &rel_path,
        StoreConfig {
            reader_pool_size: 4,
            initial_now_unix: Some(1_700_000_000),
            ..StoreConfig::default()
        },
    )
    .unwrap();
    assert!(store.path().is_absolute());
    assert_eq!(store.path(), target_dir.join("rel.sqlite"));

    store.upsert_repo(sample_repo("org/rel")).await.unwrap();

    let barrier = Arc::new(Barrier::new(4));
    let mut readers = Vec::with_capacity(4);
    for _ in 0..4 {
        let s = store.clone();
        let b = Arc::clone(&barrier);
        readers.push(tokio::spawn(async move {
            s.read(move |conn| {
                b.wait();
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM repos WHERE repo = 'org/rel'",
                    [],
                    |r| r.get(0),
                )?;
                Ok(count)
            })
            .await
        }));
    }

    for reader in readers {
        assert_eq!(reader.await.unwrap().unwrap(), 1);
    }

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn migration_0014_retains_pending_revocations_after_broker_acknowledgment() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("revocations.sqlite");
    let profile = SchemaProfile::Foremand;
    {
        let mut conn = Connection::open(&db_path).unwrap();
        configure_writer_connection(&conn).unwrap();
        let migrations = profile.builtin_migrations();
        let cutoff = migrations.partition_point(|migration| migration.version < 14);
        run_migrations(&mut conn, &migrations[..cutoff], 100).unwrap();
        conn.execute(
            "INSERT INTO pending_revocations (cap_id, exp_unix) VALUES ('cap-a', 200)",
            [],
        )
        .unwrap();
    }

    let store = Store::open_with_config(
        &db_path,
        StoreConfig::default().with_schema_profile(profile),
    )
    .unwrap();
    assert!(store.remove_pending_revocation("cap-a").await.unwrap());
    store
        .record_capability_revocation("cap-a", 150)
        .await
        .unwrap();
    assert!(store.is_capability_revoked("cap-a", 199).await.unwrap());
    assert!(!store.is_capability_revoked("cap-a", 200).await.unwrap());
    assert_eq!(
        store
            .prune_expired_capability_revocations(200)
            .await
            .unwrap(),
        1
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn migration_0005_sidecar_tables_roundtrip_invariants_and_cascade_on_repo_delete() {
    use foreman_store::sql::query_vec;
    use foreman_store::{MAX_MAIN_HEALTH_COMMITS, StoredCommitCheck, StoredMainHealthCommit};
    use std::collections::HashSet;

    let store = TempStore::open().unwrap();
    store.upsert_repo(sample_repo("org/app")).await.unwrap();
    store.upsert_repo(sample_repo("org/other")).await.unwrap();
    let attention = || {
        store.read(|conn| {
            query_vec(
                conn,
                "SELECT repo, pr_number FROM pr_attention_timestamps ORDER BY repo, pr_number",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
        })
    };

    store
        .set_pr_files(PrFilesUpdate {
            repo: "Org/App",
            pr_number: 10,
            head_sha: "aaa",
            files: vec!["a.rs".into()],
            updated_at: 100,
        })
        .await
        .unwrap();
    store
        .set_pr_files(PrFilesUpdate {
            repo: "org/app",
            pr_number: 11,
            head_sha: "bbb",
            files: vec!["b.rs".into()],
            updated_at: 100,
        })
        .await
        .unwrap();
    assert_eq!(
        store.list_pr_files_for_repo("org/app").await.unwrap()[&10].files,
        vec!["a.rs"]
    );
    assert!(
        store
            .invalidate_pr_files_if_head_differs("org/app", 10, "ccc")
            .await
            .unwrap()
    );
    let remaining = store.list_pr_files_for_repo("org/app").await.unwrap();
    assert!(!remaining.contains_key(&10));
    store
        .set_pr_files(PrFilesUpdate {
            repo: "org/app",
            pr_number: 10,
            head_sha: "ccc",
            files: vec!["c.rs".into()],
            updated_at: 110,
        })
        .await
        .unwrap();
    let mk_pull = |number: u64, state: &str, auto_merge: bool, updated_at: i64| PullRecord {
        repo: "org/app".into(),
        number,
        head_sha: "ccc".into(),
        base_sha: "ddd".into(),
        merge_base_sha: None,
        branch: format!("pr-{number}"),
        state: state.into(),
        draft: false,
        auto_merge,
        mergeable_local: MergeableLocal::Clean,
        conflicting_files: None,
        checks_json: "[]".into(),
        reviews_json: "[]".into(),
        closing_issues: vec![],
        updated_at,
    };
    let ts1 = store
        .observe_open_pulls(
            "org/app",
            vec![
                mk_pull(10, "open", true, 500),
                mk_pull(12, "open", false, 900),
            ],
            800,
        )
        .await
        .unwrap();
    assert_eq!(ts1[&10].first_seen_at, 500);
    assert_eq!(ts1[&10].disabled_at, None);
    assert_eq!(ts1[&12].first_seen_at, 800); // clamped to min(updated_at, now)

    let ts2 = store
        .observe_open_pulls("org/app", vec![mk_pull(10, "open", false, 1_500)], 1_200)
        .await
        .unwrap();
    assert_eq!(ts2[&10].first_seen_at, 500);
    assert_eq!(ts2[&10].disabled_at, Some(1_200));
    assert!(!ts2.contains_key(&12));

    let ts3 = store
        .observe_open_pulls("org/app", vec![mk_pull(10, "open", true, 1_600)], 1_600)
        .await
        .unwrap();
    assert_eq!(ts3[&10].first_seen_at, 500);
    assert_eq!(ts3[&10].disabled_at, None);

    store
        .write_tx(|tx| {
            tx.execute(
                "INSERT INTO pr_attention_timestamps (repo, pr_number, first_seen_at, last_auto_merge)
                 VALUES ('org/app', 12, 1600, 0), ('org/other', 11, 1600, 1)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    store
        .set_pr_files(PrFilesUpdate {
            repo: "org/other",
            pr_number: 11,
            head_sha: "ccc",
            files: vec!["other.rs".into()],
            updated_at: 100,
        })
        .await
        .unwrap();

    let keep = (10_000..50_000).chain([10, u64::MAX]).collect();
    assert_eq!(store.prune_pr_files("Org/App", keep).await.unwrap(), 1);
    let remaining = store.list_pr_files_for_repo("org/app").await.unwrap();
    assert_eq!(remaining.len(), 1);
    assert!(remaining.contains_key(&10));
    assert_eq!(
        attention().await.unwrap(),
        vec![("org/app".into(), 10), ("org/other".into(), 11)]
    );
    assert_eq!(
        store
            .prune_pr_files("org/other", HashSet::new())
            .await
            .unwrap(),
        1
    );
    assert!(
        store
            .list_pr_files_for_repo("org/other")
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(attention().await.unwrap(), vec![("org/app".into(), 10)]);

    for i in 0..7 {
        store
            .record_main_health_head_commit("org/app", &format!("{i:040x}"))
            .await
            .unwrap();
    }
    let commits = store
        .list_main_health_commits("org/app")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(commits.len(), MAX_MAIN_HEALTH_COMMITS);
    assert_eq!(commits[0].oid, format!("{:040x}", 6));
    assert!(
        !store
            .upsert_main_health_commit_check(
                "org/app",
                &format!("{:040x}", 99),
                StoredCommitCheck {
                    name: "CI".into(),
                    state: "failure".into(),
                    ..StoredCommitCheck::default()
                },
                false,
            )
            .await
            .unwrap()
    );
    assert!(
        store
            .upsert_main_health_commit_check(
                "org/app",
                &commits[0].oid,
                StoredCommitCheck {
                    name: "CI".into(),
                    state: "failed".into(),
                    issuer: Some("gh".into()),
                    ..StoredCommitCheck::default()
                },
                false,
            )
            .await
            .unwrap()
    );
    let updated = store
        .list_main_health_commits("org/app")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated[0].checks[0].state, "FAILURE");
    store
        .replace_main_health_commits(
            "org/app",
            vec![StoredMainHealthCommit {
                oid: format!("{:040x}", 10),
                checks: vec![StoredCommitCheck {
                    name: "CI".into(),
                    state: "passed".into(),
                    ..StoredCommitCheck::default()
                }],
            }],
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .list_main_health_commits("org/app")
            .await
            .unwrap()
            .unwrap()[0]
            .checks[0]
            .state,
        "SUCCESS"
    );

    store
        .enqueue_pending_revocation("cap-a", 1_000)
        .await
        .unwrap();
    store
        .enqueue_pending_revocation("cap-a", 800)
        .await
        .unwrap();
    store
        .enqueue_pending_revocation("cap-a", 2_000)
        .await
        .unwrap();
    store
        .enqueue_pending_revocation("cap-b", 500)
        .await
        .unwrap();
    let active = store.list_unexpired_pending_revocations(900).await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].cap_id, "cap-a");
    assert_eq!(active[0].exp_unix, 2_000);
    assert_eq!(
        store.prune_expired_pending_revocations(900).await.unwrap(),
        1
    );
    assert!(store.remove_pending_revocation("cap-a").await.unwrap());
    assert!(
        store
            .list_unexpired_pending_revocations(0)
            .await
            .unwrap()
            .is_empty()
    );

    remove_repo_row(&store, "org/app").await;
    assert!(
        store
            .list_pr_files_for_repo("org/app")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(attention().await.unwrap().is_empty());
    assert!(
        store
            .list_main_health_commits("org/app")
            .await
            .unwrap()
            .is_none()
    );

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn migration_0006_scheduler_slots_port_leases_pressure_and_quotas() {
    use std::collections::BTreeSet;

    use foreman_protocol::{PressureLevel, SlotKind};
    use foreman_store::{
        BuildSlotAcquireRequest, NewHostPressureSample, PortLeaseRecord, RepoQuotaRecord,
        SlotAcquireOutcome, SlotHeartbeatOutcome, SlotReleaseOutcome, format_rfc3339_utc,
    };

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("scheduler.sqlite");

    let foremand_store = Store::open_with_config(
        &db_path,
        StoreConfig {
            initial_now_unix: Some(1_700_000_000),
            ..StoreConfig::default().with_schema_profile(SchemaProfile::Foremand)
        },
    )
    .unwrap();
    let foremand_versions: Vec<i64> = foremand_store
        .applied_migrations()
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.version)
        .collect();
    assert_eq!(
        foremand_versions,
        vec![
            1, 2, 3, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 17, 18, 19, 21, 22, 23, 24, 25
        ]
    );
    foremand_store.shutdown().await.unwrap();

    let store = Store::open_with_config(
        &db_path,
        StoreConfig {
            initial_now_unix: Some(1_700_000_010),
            ..StoreConfig::default().with_schema_profile(SchemaProfile::Full)
        },
    )
    .unwrap();
    let full_versions: Vec<i64> = store
        .applied_migrations()
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.version)
        .collect();
    assert_eq!(
        full_versions,
        vec![
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
            25
        ]
    );

    let now = 1_700_000_100;
    let build = move |lease_id, holder_id| BuildSlotAcquireRequest {
        lease_id,
        kind: SlotKind::Build,
        max_slots: 6,
        max_per_holder: None,
        holder_id,
        repo: None,
        now_unix: now,
        ttl_secs: 120,
    };
    assert!(matches!(
        store
            .acquire_build_slot_atomic(BuildSlotAcquireRequest {
                ttl_secs: 0,
                ..build("lease-zero-ttl".into(), "holder-0".into())
            })
            .await,
        Err(StoreError::InvalidValue { .. })
    ));
    let mut handles = Vec::new();
    for i in 0..12u32 {
        let s = store.clone();
        handles.push(tokio::spawn(async move {
            s.acquire_build_slot_atomic(build(format!("lease-{i}"), format!("holder-{i}")))
                .await
                .unwrap()
        }));
    }
    let mut acquired = Vec::new();
    let mut full_count = 0usize;
    for h in handles {
        match h.await.unwrap() {
            SlotAcquireOutcome::Acquired(rec) => acquired.push(rec),
            SlotAcquireOutcome::Full {
                earliest_expires_at,
            } => {
                assert_eq!(earliest_expires_at, Some(format_rfc3339_utc(now + 120)));
                full_count += 1;
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
    assert_eq!(acquired.len(), 6);
    assert_eq!(full_count, 6);
    let slot_indices: BTreeSet<u32> = acquired.iter().map(|r| r.slot_index).collect();
    assert_eq!(slot_indices, (0..6).collect::<BTreeSet<u32>>());

    let target = &acquired[0];
    assert!(matches!(
        store
            .heartbeat_build_slot(&target.lease_id, Some("impostor"), now + 10, 120)
            .await
            .unwrap(),
        SlotHeartbeatOutcome::HolderMismatch { .. }
    ));
    assert!(matches!(
        store
            .release_build_slot(&target.lease_id, Some("impostor"), now + 10)
            .await
            .unwrap(),
        SlotReleaseOutcome::HolderMismatch { .. }
    ));
    assert!(matches!(
        store
            .heartbeat_build_slot(&target.lease_id, Some(&target.holder_id), now + 10, 0)
            .await,
        Err(StoreError::InvalidValue { .. })
    ));
    let hb = store
        .heartbeat_build_slot(&target.lease_id, Some(&target.holder_id), now + 30, 120)
        .await
        .unwrap();
    match hb {
        SlotHeartbeatOutcome::Updated(rec) => {
            assert_eq!(rec.expires_at, format_rfc3339_utc(now + 150));
        }
        other => panic!("expected Updated, got {other:?}"),
    }
    let other_lease = &acquired[1];
    assert!(matches!(
        store
            .heartbeat_build_slot(
                &other_lease.lease_id,
                Some(&other_lease.holder_id),
                now + 121,
                120
            )
            .await
            .unwrap(),
        SlotHeartbeatOutcome::NotFound
    ));
    let expired_release_target = &acquired[2];
    assert!(matches!(
        store
            .release_build_slot(
                &expired_release_target.lease_id,
                Some("impostor"),
                now + 121
            )
            .await
            .unwrap(),
        SlotReleaseOutcome::NotFound
    ));

    let lowered = store
        .acquire_build_slot_atomic(BuildSlotAcquireRequest {
            max_slots: 1,
            now_unix: now + 125,
            ..build("lease-lowered".into(), "holder-lowered".into())
        })
        .await
        .unwrap();
    assert!(matches!(lowered, SlotAcquireOutcome::Full { .. }));

    let holder_capped = BuildSlotAcquireRequest {
        max_per_holder: Some(1),
        now_unix: now + 125,
        ..build("lease-reclaimed".into(), "holder-new".into())
    };
    let reclaimed = store
        .acquire_build_slot_atomic(holder_capped.clone())
        .await
        .unwrap();
    assert!(matches!(reclaimed, SlotAcquireOutcome::Acquired(_)));
    let second_same_holder = store
        .acquire_build_slot_atomic(BuildSlotAcquireRequest {
            lease_id: "lease-holder-dup".into(),
            ..holder_capped
        })
        .await
        .unwrap();
    assert!(matches!(
        second_same_holder,
        SlotAcquireOutcome::HolderLimitReached {
            max_per_holder: 1,
            ..
        }
    ));
    assert_eq!(
        store
            .release_build_slots_for_holder("holder-new")
            .await
            .unwrap(),
        1
    );
    let _ = store.prune_expired_build_slots(now + 1_000).await.unwrap();
    assert!(
        store
            .list_active_build_slots(Some(SlotKind::Build), now + 1_000)
            .await
            .unwrap()
            .is_empty()
    );

    store.upsert_repo(sample_repo("org/app")).await.unwrap();
    store
        .upsert_repo_quota(RepoQuotaRecord {
            repo: "Org/App".into(),
            max_lanes: Some(3),
            max_builds: Some(1),
            weight: 4,
            updated_at: format_rfc3339_utc(now),
        })
        .await
        .unwrap();
    let quota = store.get_repo_quota("org/app").await.unwrap().unwrap();
    assert_eq!(quota.max_lanes, Some(3));
    assert_eq!(quota.max_builds, Some(1));
    assert_eq!(quota.weight, 4);
    assert_eq!(store.list_repo_quotas().await.unwrap().len(), 1);
    assert!(
        store
            .upsert_repo_quota(RepoQuotaRecord {
                repo: "org/app".into(),
                max_lanes: None,
                max_builds: None,
                weight: 0,
                updated_at: format_rfc3339_utc(now),
            })
            .await
            .is_err()
    );

    let repo_capped = BuildSlotAcquireRequest {
        repo: Some("org/app".into()),
        now_unix: now + 2_000,
        ttl_secs: 60,
        ..build("repo-b-1".into(), "att-1".into())
    };
    let first_repo_build = store
        .acquire_build_slot_atomic(repo_capped.clone())
        .await
        .unwrap();
    assert!(matches!(first_repo_build, SlotAcquireOutcome::Acquired(_)));
    let second_repo_build = store
        .acquire_build_slot_atomic(BuildSlotAcquireRequest {
            lease_id: "repo-b-2".into(),
            holder_id: "att-2".into(),
            ..repo_capped
        })
        .await
        .unwrap();
    assert!(matches!(
        second_repo_build,
        SlotAcquireOutcome::RepoLimitReached { max_builds: 1, .. }
    ));

    store
        .insert_lane(starting_lane("att-port-1", "org/app", 42, 1))
        .await
        .unwrap();
    store
        .upsert_port_lease(PortLeaseRecord {
            slot: 2,
            attempt_id: "att-port-1".into(),
            port_base: 50_200,
            port_count: 100,
            leased_at: format_rfc3339_utc(now),
        })
        .await
        .unwrap();
    assert_eq!(store.list_port_leases().await.unwrap().len(), 1);

    remove_repo_row(&store, "org/app").await;
    assert!(store.list_port_leases().await.unwrap().is_empty());
    assert!(store.list_repo_quotas().await.unwrap().is_empty());

    for i in 0..15i64 {
        store
            .record_host_pressure_sample(
                NewHostPressureSample {
                    sampled_at: format_rfc3339_utc(now + i),
                    level: if i % 2 == 0 {
                        PressureLevel::Normal
                    } else {
                        PressureLevel::Warn
                    },
                    total_bytes: 36 * 1024 * 1024 * 1024,
                    available_bytes: 16 * 1024 * 1024 * 1024,
                    swap_used_bytes: 0,
                    raw_level: if i % 2 == 0 { 1 } else { 2 },
                },
                5,
            )
            .await
            .unwrap();
    }
    let samples = store.list_recent_host_pressure_samples(20).await.unwrap();
    assert_eq!(samples.len(), 5);
    assert_eq!(samples[0].sampled_at, format_rfc3339_utc(now + 14));
    assert_eq!(samples[4].sampled_at, format_rfc3339_utc(now + 10));

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn migration_0007_authority_state_roles_findings_and_optimistic_concurrency() {
    use foreman_protocol::HealthFailureKind;
    use foreman_store::{
        AdminAlertWriteOutcome, AlertLifecycle, AlertRecord, ApprovalRecord, ApprovalUpdate,
        AuthorityGrantRecord, AuthorityMutationOutcome, AuthorityRoleRecord, NewFinding,
        RouteExhaustionRecord, SchemaProfile,
    };

    let store = TempStore::open_with_profile(SchemaProfile::Foremand).unwrap();
    let list_grants = |all, now| store.list_authority_grants(Some("acme/app"), all, now);

    assert_eq!(store.authority_revision().await.unwrap(), 1);

    let grant = AuthorityGrantRecord {
        grant_id: "g-1".into(),
        repo: "acme/app".into(),
        scope: r#"{"actions":["pr-closure"],"revision":1,"updated_at":"2026-01-01T00:00:00Z"}"#
            .into(),
        granted_by: "founder".into(),
        expires_at: None,
        revoked_at: None,
        created_at: 1_700_000_000,
    };
    assert!(matches!(
        store
            .create_authority_grant_checked(grant.clone(), Some(1), "2026-01-01T00:00:00Z".into())
            .await
            .unwrap(),
        AuthorityMutationOutcome::Applied { revision: 2, .. }
    ));
    assert_eq!(store.authority_revision().await.unwrap(), 2);
    assert!(list_grants(false, 1_700_000_000).await.unwrap().is_empty());
    assert_eq!(
        list_grants(true, 1_700_000_000).await.unwrap(),
        vec![grant.clone()]
    );

    assert!(matches!(
        store
            .create_authority_grant_checked(grant.clone(), Some(2), "2026-01-01T00:00:01Z".into())
            .await
            .unwrap(),
        AuthorityMutationOutcome::AlreadyExists
    ));
    assert!(matches!(
        store
            .update_authority_grant_checked(
                AuthorityGrantUpdateRequest {
                    grant_id: "g-1",
                    repo: "acme/app",
                    expect_revision: 1,
                    updated_at: "2026-01-01T00:00:01Z".into(),
                    dry_run: false,
                },
                |prev| Ok::<_, ()>((prev.scope.clone(), Some(1_800_000_500))),
            )
            .await
            .unwrap()
            .unwrap(),
        AuthorityMutationOutcome::RevisionConflict {
            expected: 1,
            current: 2
        }
    ));

    assert!(matches!(
        store
            .update_authority_grant_checked(
                AuthorityGrantUpdateRequest {
                    grant_id: "g-1",
                    repo: "acme/app",
                    expect_revision: 2,
                    updated_at: "2026-01-01T00:00:02Z".into(),
                    dry_run: false,
                },
                |prev| Ok::<_, ()>((prev.scope.clone(), Some(1_800_000_500))),
            )
            .await
            .unwrap()
            .unwrap(),
        AuthorityMutationOutcome::Applied { revision: 3, .. }
    ));
    let active = list_grants(false, 1_800_000_499).await.unwrap();
    assert!(matches!(active.as_slice(), [row] if row.grant_id == grant.grant_id));
    assert!(list_grants(false, 1_800_000_500).await.unwrap().is_empty());
    assert_eq!(list_grants(true, 1_800_000_500).await.unwrap(), active);

    assert!(matches!(
        store
            .revoke_authority_grant_checked(AuthorityGrantRevokeRequest {
                grant_id: "g-1",
                repo: "acme/app",
                expect_revision: Some(3),
                revoked_at: 1_700_000_100,
                updated_at: "2026-01-01T00:00:03Z".into(),
            })
            .await
            .unwrap(),
        AuthorityMutationOutcome::Applied { revision: 4, .. }
    ));
    assert_eq!(store.authority_revision().await.unwrap(), 4);
    assert!(matches!(
        store
            .revoke_authority_grant_checked(AuthorityGrantRevokeRequest {
                grant_id: "g-1",
                repo: "acme/app",
                expect_revision: Some(4),
                revoked_at: 1_700_000_200,
                updated_at: "2026-01-01T00:00:04Z".into(),
            })
            .await
            .unwrap(),
        AuthorityMutationOutcome::NoChange { revision: 4, .. }
    ));
    assert!(matches!(
        store
            .update_authority_grant_checked(
                AuthorityGrantUpdateRequest {
                    grant_id: "g-1",
                    repo: "acme/app",
                    expect_revision: 4,
                    updated_at: "2026-01-01T00:00:04Z".into(),
                    dry_run: false,
                },
                |prev| Ok::<_, ()>((prev.scope.clone(), Some(1_800_000_999))),
            )
            .await
            .unwrap()
            .unwrap(),
        AuthorityMutationOutcome::Revoked
    ));
    assert!(
        store
            .get_authority_grant("g-1")
            .await
            .unwrap()
            .unwrap()
            .revoked_at
            .is_some()
    );
    assert!(
        store
            .list_authority_grants(Some("acme/app"), false, 1_700_000_100)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .list_authority_grants(Some("acme/app"), true, 1_700_000_100)
            .await
            .unwrap()
            .len(),
        1
    );

    assert!(matches!(
        store
            .set_authority_role_checked(
                AuthorityRoleRecord {
                    repo: "acme/app".into(),
                    role: "routine".into(),
                    actor: "founder".into(),
                    expires_at: Some(1_800_000_000),
                    retry_cap: None,
                    updated_at: "2026-01-01T00:00:04Z".into(),
                },
                Some(4),
            )
            .await
            .unwrap(),
        AuthorityMutationOutcome::Applied { revision: 5, .. }
    ));
    assert_eq!(store.authority_revision().await.unwrap(), 5);
    assert!(matches!(
        store
            .clear_authority_role_checked("acme/app", Some(5), "2026-01-01T00:00:05Z".into())
            .await
            .unwrap(),
        AuthorityMutationOutcome::Applied { revision: 6, .. }
    ));
    assert_eq!(store.authority_revision().await.unwrap(), 6);
    assert!(matches!(
        store
            .clear_authority_role_checked("acme/app", Some(6), "2026-01-01T00:00:06Z".into())
            .await
            .unwrap(),
        AuthorityMutationOutcome::NoChange {
            revision: 6,
            record: None
        }
    ));

    let mut findings = Vec::new();
    for issue in [Some(12), None] {
        let finding = NewFinding {
            repo: "acme/app".into(),
            issue,
            category: "perf".into(),
            message: "slow query".into(),
            created_at: "2026-01-01T00:00:06Z".into(),
        };
        findings.push(
            store
                .insert_finding_if_unique(finding.clone())
                .await
                .unwrap()
                .unwrap(),
        );
        assert!(
            store
                .insert_finding_if_unique(NewFinding {
                    created_at: "2026-01-01T00:00:07Z".into(),
                    ..finding.clone()
                })
                .await
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            store
                .insert_finding_if_unique(NewFinding {
                    issue: Some(0),
                    ..finding
                })
                .await,
            Err(StoreError::Sqlite(_))
        ));
    }
    assert_eq!(
        store
            .list_findings(Some("acme/app"), Some(12), None)
            .await
            .unwrap(),
        findings[..1]
    );
    assert_eq!(
        store
            .list_findings(Some("acme/app"), None, None)
            .await
            .unwrap(),
        findings
    );
    let newest_first: Vec<_> = findings.iter().rev().cloned().collect();
    for (scope, limit, expected, truncated) in [
        (None, 2, &newest_first[..], false),
        (None, 1, &newest_first[..1], true),
        (Some(vec![12]), 2, &newest_first[..], false),
        (Some(vec![12]), 1, &newest_first[..1], true),
        (Some(vec![13]), 1, &newest_first[..1], false),
        (Some(vec![]), 1, &[], false),
        (Some(vec![u64::MAX]), 1, &[], false),
    ] {
        let scope: Option<BTreeSet<u64>> = scope.map(BTreeSet::from_iter);
        let (listed, more) = store
            .list_scoped_findings("acme/app", scope.as_ref(), limit)
            .await
            .unwrap();
        assert_eq!(
            (listed.as_slice(), more),
            (expected, truncated),
            "{scope:?} limit {limit}"
        );
    }

    store
        .insert_approval(ApprovalRecord {
            approval_id: "appr-1".into(),
            repo: "acme/app".into(),
            issue: Some(1),
            pr: Some(2),
            kind: "publish-required-status".into(),
            decision: "pending".into(),
            decided_by: "{}".into(),
            commit_sha: Some("a".repeat(40)),
            created_at: 1_700_000_000,
        })
        .await
        .unwrap();
    let mutated = store
        .mutate_approval_record("appr-1", "acme/app", false, |rec, _| {
            assert!(rec.is_some());
            Ok::<_, ()>((
                true,
                Some(ApprovalUpdate {
                    decision: "authorized".into(),
                    decided_by: "{}".into(),
                    commit_sha: Some("a".repeat(40)),
                }),
            ))
        })
        .await
        .unwrap()
        .unwrap();
    assert!(mutated);
    assert_eq!(
        store
            .list_approvals_filtered(None, Some(1), None)
            .await
            .unwrap()[0]
            .decision,
        "authorized"
    );

    let alert = AlertRecord {
        fingerprint: "admin:acme/app:outage".into(),
        repo: "acme/app".into(),
        lifecycle: AlertLifecycle::Health,
        kind: HealthFailureKind::Infrastructure,
        commit_sha: String::new(),
        checks_json: "{}".into(),
        truncated: false,
        resolved_at: None,
        created_at: 1_700_000_000,
        updated_at: 1_700_000_000,
    };
    assert!(matches!(
        store
            .record_admin_alert_atomic(alert.clone(), 1_700_000_000, 30 * 86_400, false)
            .await
            .unwrap(),
        AdminAlertWriteOutcome::Recorded(_)
    ));
    assert!(matches!(
        store
            .record_admin_alert_atomic(alert.clone(), 1_700_000_100, 30 * 86_400, false)
            .await
            .unwrap(),
        AdminAlertWriteOutcome::Duplicate(_)
    ));
    let reopened_ts = 1_700_000_000 + 31 * 86_400;
    let mut reopened = alert;
    reopened.created_at = reopened_ts;
    reopened.updated_at = reopened_ts;
    assert!(matches!(
        store
            .record_admin_alert_atomic(reopened, reopened_ts, 30 * 86_400, false)
            .await
            .unwrap(),
        AdminAlertWriteOutcome::Recorded(r) if r.created_at == reopened_ts
    ));
    assert_eq!(
        store
            .get_alert("admin:acme/app:outage")
            .await
            .unwrap()
            .unwrap()
            .created_at,
        reopened_ts
    );

    store
        .upsert_route_exhaustion(RouteExhaustionRecord {
            role: "implementer".into(),
            harness: "claude".into(),
            route: "claude".into(),
            reason: "429".into(),
            reset_at: Some(1_800_000_000),
            marked_at: 1_700_000_000,
        })
        .await
        .unwrap();
    store
        .upsert_route_exhaustion(RouteExhaustionRecord {
            role: "designer".into(),
            harness: "codex".into(),
            route: "claude".into(),
            reason: "expired".into(),
            reset_at: Some(1_600_000_000),
            marked_at: 1_500_000_000,
        })
        .await
        .unwrap();
    assert_eq!(
        store
            .clear_route_exhaustions_matching("claude", None, 1_700_000_000, true)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .clear_route_exhaustions_matching("claude", None, 1_700_000_000, false)
            .await
            .unwrap(),
        1
    );

    store.shutdown().await.unwrap();
}

async fn remove_repo_row(store: &Store, repo: &str) {
    let repo = repo.to_owned();
    assert_eq!(
        store
            .write_tx(move |tx| Ok(tx.execute("DELETE FROM repos WHERE repo = ?1", [repo])?))
            .await
            .unwrap(),
        1
    );
}
