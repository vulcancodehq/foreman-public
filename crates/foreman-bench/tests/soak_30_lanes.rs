//! Real 30-lane x 8-repo soak integration test against an in-process `foremand`.

use std::process::Command;

use foreman_bench::{RELAXED_SCAFFOLDING_RSS_BYTES, SoakConfig, run_soak};

#[test]
fn soak_30_lanes_across_8_repos_meets_all_invariants() {
    const CHILD: &str = "FOREMAN_TEST_SOAK_CHILD";
    if std::env::var_os(CHILD).is_some() {
        foreman_protocol::fs::trust_process_temp_dir().unwrap();
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(check_soak_invariants());
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let output = Command::new("/bin/sh")
        .args([
            "-c",
            r#"
set -eu
soft=$(ulimit -Sn)
hard=$(ulimit -Hn)
target=1024
if [ "$hard" != unlimited ] && [ "$hard" -lt "$target" ]; then
    target=$hard
fi
if [ "$soft" != unlimited ] && [ "$soft" -lt "$target" ]; then
    ulimit -Sn "$target"
fi
exec "$@"
"#,
            "sh",
        ])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            stringify!(soak_30_lanes_across_8_repos_meets_all_invariants),
            "--nocapture",
        ])
        .current_dir(temp.path())
        .env_clear()
        .env(CHILD, "1")
        .env("HOME", temp.path())
        .env("TMPDIR", temp.path())
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "soak test child exited {}:\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn check_soak_invariants() {
    let config = SoakConfig {
        enforce_strict_slas: false,
        ..SoakConfig::default()
    };
    let report = run_soak(config.clone())
        .await
        .expect("30-lane soak benchmark must execute cleanly");

    assert!(
        report.passed,
        "soak benchmark failed one or more gates:\n{}",
        report.render_human()
    );

    assert_eq!(report.repos_count, 8);
    assert!(
        report.total_active_issues_peak >= 30,
        "expected >= 30 active issues, got {}",
        report.total_active_issues_peak
    );
    assert!(
        report.active_coding_lanes_peak > 0 && report.active_coding_lanes_peak <= 14,
        "live coding out of bounds (1..=14): {}",
        report.active_coding_lanes_peak
    );
    assert_eq!(report.unique_port_bases_observed, 30);

    assert_eq!(report.build_jobs_completed, 18);
    assert_eq!(
        report.max_concurrent_build_slots, 6,
        "expected Stage B to saturate all 6 build slots, got {}",
        report.max_concurrent_build_slots
    );
    assert_eq!(report.leaked_build_slots, 0);

    assert_eq!(report.churn_pushes_completed, config.churn_pushes);
    assert_eq!(report.conflict_wake_latency.count, config.churn_pushes);
    assert_eq!(report.disjoint_false_conflicts, 0);

    assert_eq!(report.rpc_requests_completed, config.rpc_requests);
    assert_eq!(report.sqlite_lock_errors, 0);

    let rss = report
        .scaffolding_rss_bytes
        .expect("native RSS must be available on macOS/Linux");
    assert!(
        rss > 0 && rss < RELAXED_SCAFFOLDING_RSS_BYTES,
        "scaffolding RSS {rss} out of relaxed debug ceiling (0..{RELAXED_SCAFFOLDING_RSS_BYTES})"
    );
    assert_eq!(report.leaked_ports, 0);
}

#[test]
fn soak_config_rejects_invalid_dimensions() {
    let invalid = [
        SoakConfig {
            repos: 0,
            ..SoakConfig::default()
        },
        SoakConfig {
            lanes: 0,
            ..SoakConfig::default()
        },
        SoakConfig {
            lanes: 8,
            max_active_coding: 14,
            ..SoakConfig::default()
        },
        SoakConfig {
            max_builds: 0,
            ..SoakConfig::default()
        },
        SoakConfig {
            churn_pushes: 100,
            ..SoakConfig::default()
        },
    ];
    for cfg in invalid {
        assert!(cfg.validate().is_err(), "expected invalid config: {cfg:?}");
    }
    #[cfg(target_pointer_width = "64")]
    {
        let overflow = SoakConfig {
            lanes: (u32::MAX as usize) + 1,
            ..SoakConfig::default()
        };
        assert!(
            overflow.validate().is_err(),
            "lanes exceeding u32::MAX must be rejected"
        );
    }
    assert!(SoakConfig::default().validate().is_ok());
}
