use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::{self, Permissions};
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use foreman_git::{
    BaseTreeManager, CloneStrategy, ConflictCandidate, ConflictOracle, DiffTreeOptions, GitError,
    LockfileKind, ManifestEnvSalt, MirrorManager, ProvisionOptions, ReaperConfigError,
    RefValidationError, RepoSlug, SlugValidationError, WorkspaceReaper, WorkspaceReaperConfig,
    clone_git_snapshot, compute_dependency_manifest_hash,
    compute_dependency_manifest_hash_with_limit, ensure_git_snapshot, git_snapshot_digest,
    git_snapshot_path, provision_workspace, validate_commit_sha, validate_git_ref,
    validate_remote_url, validate_repo_path,
};
use foreman_protocol::MergeableLocal;
use foreman_test_support::{TestGitRepo, git};
use tempfile::TempDir;

#[test]
fn slug_and_input_validation_table() {
    let valid_slugs = [
        ("vulcancodehq/foreman", "vulcancodehq", "foreman"),
        ("Org-1/Repo_2.rs", "Org-1", "Repo_2.rs"),
        ("owner/.github", "owner", ".github"),
    ];
    for (input, owner, name) in valid_slugs {
        let slug = RepoSlug::parse(input).expect("valid slug");
        assert_eq!(slug.owner(), owner);
        assert_eq!(slug.name(), name);
        assert_eq!(slug.as_str(), input);

        let serialized = serde_json::to_string(&slug).unwrap();
        let roundtrip: RepoSlug = serde_json::from_str(&serialized).unwrap();
        assert_eq!(roundtrip, slug);
    }

    let upper = RepoSlug::parse("VulcanCodeHQ/Foreman").unwrap();
    let lower = RepoSlug::parse("vulcancodehq/foreman").unwrap();
    assert!(upper.eq_canonical(&lower));
    assert_eq!(upper.canonical_key(), "vulcancodehq/foreman");
    assert_eq!(upper.canonical(), lower);

    let invalid_slugs = [
        ("", SlugValidationError::MalformedFormat),
        ("no-slash", SlugValidationError::MalformedFormat),
        ("a/b/c", SlugValidationError::MalformedFormat),
        ("/repo", SlugValidationError::EmptySegment),
        ("owner/", SlugValidationError::EmptySegment),
        ("./repo", SlugValidationError::DotSegment),
        ("../repo", SlugValidationError::DotSegment),
        ("owner/.", SlugValidationError::DotSegment),
        ("owner/..", SlugValidationError::DotSegment),
        ("owner/re po", SlugValidationError::ForbiddenCharacter),
        ("owner/repo\\evil", SlugValidationError::ForbiddenCharacter),
        ("owner/repo\0", SlugValidationError::ForbiddenCharacter),
        ("owner/repo\n", SlugValidationError::ForbiddenCharacter),
        ("owner/repo\x07", SlugValidationError::ForbiddenCharacter),
    ];
    for (input, expected_reason) in invalid_slugs {
        let slug_err = RepoSlug::parse(input).unwrap_err();
        assert_eq!(slug_err.reason, expected_reason);
        let err: GitError = slug_err.into();
        assert!(
            matches!(err, GitError::InvalidRepoSlug { reason, .. } if reason == expected_reason),
            "input {input:?} expected {expected_reason:?}, got {err:?}"
        );
        let json = serde_json::to_string(input).unwrap();
        assert!(serde_json::from_str::<RepoSlug>(&json).is_err());
    }

    assert!(validate_commit_sha(&"A".repeat(40)).is_ok());
    assert!(matches!(
        validate_commit_sha("-0123456789abcdef0123456789abcdef0123456"),
        Err(GitError::InvalidSha { .. })
    ));
    assert!(matches!(
        validate_commit_sha("abc123"),
        Err(GitError::InvalidSha { .. })
    ));

    assert!(validate_git_ref("refs/heads/main").is_ok());
    assert!(matches!(
        validate_git_ref("--all"),
        Err(GitError::InvalidRef {
            reason: RefValidationError::LeadingDash,
            ..
        })
    ));
    assert!(matches!(
        validate_remote_url("--upload-pack=evil"),
        Err(GitError::InvalidRemoteUrl {
            reason: RefValidationError::LeadingDash,
            ..
        })
    ));

    for valid_remote in [
        "https://github.com/org/repo.git",
        "ssh://git@github.com/org/repo.git",
        "git+ssh://git@github.com/org/repo.git",
        "ssh+git://git@github.com/org/repo.git",
        "git@github.com:org/repo.git",
    ] {
        assert!(
            validate_remote_url(valid_remote).is_ok(),
            "expected valid remote URL: {valid_remote:?}"
        );
    }

    let secret_cases = [
        (
            "-https://x-access-token:super-secret-token-999@github.com/org/repo.git",
            "super-secret-token-999",
            RefValidationError::LeadingDash,
        ),
        (
            "https://user:secret;value@example.com/repo.git",
            "secret;value",
            RefValidationError::EmbeddedCredentials,
        ),
        (
            "https://user:a:b;c=d@example.com/repo.git",
            "a:b;c=d",
            RefValidationError::EmbeddedCredentials,
        ),
        (
            "https://user:secret value@example.com/repo.git",
            "secret value",
            RefValidationError::EmbeddedCredentials,
        ),
        (
            "https://user:secret'value@example.com/repo.git",
            "secret'value",
            RefValidationError::EmbeddedCredentials,
        ),
        (
            "https://user:secret\"value@example.com/repo.git",
            "secret\"value",
            RefValidationError::EmbeddedCredentials,
        ),
        (
            "https://user:secret\nvalue@example.com/repo.git",
            "secret\nvalue",
            RefValidationError::ForbiddenCharacter,
        ),
        (
            "ssh://git:ssh-secret-pw@github.com/org/repo.git",
            "ssh-secret-pw",
            RefValidationError::EmbeddedCredentials,
        ),
        (
            "ssh+git://git:ssh-secret-pw@github.com/org/repo.git",
            "ssh-secret-pw",
            RefValidationError::EmbeddedCredentials,
        ),
        (
            "https://ghp_secret_token@github.com/org/repo.git",
            "ghp_secret_token",
            RefValidationError::EmbeddedCredentials,
        ),
        (
            "https://user:http-secret-pw@github.com/org/repo.git",
            "http-secret-pw",
            RefValidationError::EmbeddedCredentials,
        ),
    ];
    for (url, secret, expected_reason) in secret_cases {
        let invalid_err = validate_remote_url(url).unwrap_err();
        assert!(
            matches!(
                invalid_err,
                GitError::InvalidRemoteUrl { reason, .. } if reason == expected_reason
            ),
            "expected {expected_reason:?} for {url:?}, got {invalid_err:?}"
        );
        assert!(!format!("{invalid_err}").contains(secret));
        assert!(!format!("{invalid_err:?}").contains(secret));
        assert!(format!("{invalid_err}").contains("[REDACTED]"));
    }

    assert!(matches!(
        validate_repo_path("../secret"),
        Err(GitError::InvalidRepoPath {
            reason: RefValidationError::PathTraversal,
            ..
        })
    ));
}

#[tokio::test]
async fn mirror_fetch_concurrent_serialization_and_queries() {
    let fixture_a = TestGitRepo::empty();
    fixture_a.write_file("README.md", b"hello mirror\n");
    let c1 = fixture_a.commit_all("initial");
    fixture_a.push_ref("main");

    let fixture_b = TestGitRepo::empty();
    fixture_b.write_file("lib.rs", b"pub fn x() {}\n");
    let b1 = fixture_b.commit_all("initial b");
    fixture_b.push_ref("main");

    let root = TempDir::new().expect("mirror root");
    let manager = Arc::new(MirrorManager::new(root.path()));
    let slug_a = RepoSlug::parse("VulcanCodeHQ/RepoA").unwrap();
    let slug_a_lower = RepoSlug::parse("vulcancodehq/repoa").unwrap();
    let slug_b = RepoSlug::parse("vulcancodehq/repob").unwrap();

    let mut handles = Vec::new();
    for i in 0..6 {
        let mgr = Arc::clone(&manager);
        let slug = if i % 2 == 0 {
            slug_a.clone()
        } else {
            slug_a_lower.clone()
        };
        let url = fixture_a.origin_url().to_string();
        handles.push(tokio::spawn(
            async move { mgr.ensure_mirror(&slug, &url).await },
        ));
    }
    {
        let mgr = Arc::clone(&manager);
        let slug = slug_b.clone();
        let url = fixture_b.origin_url().to_string();
        handles.push(tokio::spawn(
            async move { mgr.ensure_mirror(&slug, &url).await },
        ));
    }

    for h in handles {
        h.await.expect("task join").expect("ensure_mirror ok");
    }

    assert_eq!(manager.resolve_ref(&slug_a, "main").await.unwrap(), c1);
    assert_eq!(manager.resolve_ref(&slug_b, "main").await.unwrap(), b1);

    assert!(matches!(
        manager.resolve_ref(&slug_a, "--all").await,
        Err(GitError::InvalidRef {
            reason: RefValidationError::LeadingDash,
            ..
        })
    ));

    fixture_a.write_file("README.md", b"updated mirror\n");
    let c2 = fixture_a.commit_all("second");
    fixture_a.push_ref("main");

    fixture_a.git(&["checkout", "--orphan", "unrelated"]);
    fixture_a.git(&["rm", "-rf", "."]);
    fixture_a.write_file("orphan.txt", b"unrelated history\n");
    let orphan_sha = fixture_a.commit_all("orphan");
    fixture_a.push_ref("unrelated");

    assert_eq!(manager.ensure_commit(&slug_a, &c2).await.unwrap(), c2);

    let mut fetch_handles = Vec::new();
    for _ in 0..8 {
        let mgr = Arc::clone(&manager);
        let slug = slug_a.clone();
        fetch_handles.push(tokio::spawn(async move { mgr.fetch(&slug).await }));
    }
    for h in fetch_handles {
        h.await.expect("join").expect("concurrent fetch ok");
    }

    assert_eq!(manager.resolve_ref(&slug_a, "main").await.unwrap(), c2);
    assert_eq!(
        manager.merge_base(&slug_a, &c1, &c2).await.unwrap(),
        Some(c1.clone())
    );
    assert_eq!(
        manager.merge_base(&slug_a, &c2, &orphan_sha).await.unwrap(),
        None
    );

    let blob = manager
        .cat_file(&slug_a, &c2, "README.md", 1024)
        .await
        .unwrap();
    assert_eq!(blob, b"updated mirror\n");

    assert!(matches!(
        manager.cat_file(&slug_a, &c2, "README.md", 4).await,
        Err(GitError::BlobTooLarge { .. })
    ));

    for (cap, pathspecs, bytes, truncated) in [
        (0, &[][..], &b""[..], true),
        (3, &[][..], &b"REA"[..], true),
        (10, &[][..], &b"README.md\n"[..], false),
        (0, &["elsewhere"][..], &b""[..], false),
    ] {
        let diff = MirrorManager::diff_tree(
            &manager.mirror_path(&slug_a),
            &c1,
            &c2,
            DiffTreeOptions {
                extra_args: &["-r", "--name-only", "--no-commit-id"],
                pathspecs,
                max_stdout_bytes: cap,
                timeout: Duration::from_secs(30),
            },
        )
        .await
        .unwrap();
        assert_eq!((diff.0.as_slice(), diff.1), (bytes, truncated));
    }

    let tar = manager.archive_tar(&slug_a, &c2).await.unwrap();
    assert!(!tar.is_empty());

    let missing_sha = "f".repeat(40);
    assert!(matches!(
        manager.ensure_commit(&slug_a, &missing_sha).await,
        Err(GitError::ObjectNotFound { .. })
    ));

    let secret_slug = RepoSlug::parse("vulcancodehq/redacted-err").unwrap();
    let secret_url = "https://x-access-token:super-secret-token-999@127.0.0.1:1/org/repo.git";
    let clone_err = manager
        .ensure_mirror(&secret_slug, secret_url)
        .await
        .unwrap_err();
    assert!(matches!(
        clone_err,
        GitError::InvalidRemoteUrl {
            reason: RefValidationError::EmbeddedCredentials,
            ..
        }
    ));
    let display = format!("{clone_err}");
    let debug = format!("{clone_err:?}");
    assert!(
        !display.contains("super-secret-token-999"),
        "display leaked secret: {display}"
    );
    assert!(
        !debug.contains("super-secret-token-999"),
        "debug leaked secret: {debug}"
    );
    assert!(
        debug.contains("[REDACTED]"),
        "expected redaction marker in {debug}"
    );
}

#[tokio::test]
async fn mirror_helpers_copy_bare_repositories_and_refuse_symlinked_storage() {
    let fixture = TestGitRepo::empty();
    fixture.write_file("file.txt", b"fixture");
    fixture.add_symlink("link.txt", "file.txt");
    let sha = fixture.commit_all("files");
    fixture.push_ref("main");

    let root = TempDir::new().unwrap();
    let manager = MirrorManager::new(fs::canonicalize(root.path()).unwrap());
    let slug = RepoSlug::parse("acme/repo").unwrap();
    let mirror = manager
        .ensure_mirror(&slug, fixture.origin_url())
        .await
        .unwrap();

    assert_eq!(
        manager.cat_file(&slug, &sha, "link.txt", 8).await.unwrap(),
        b"file.txt"
    );
    assert_eq!(
        manager.origin_url(&slug).await.unwrap(),
        fixture.origin_url()
    );

    let workspaces = root.path().join("workspaces");
    let reaper = Arc::new(
        WorkspaceReaper::start(WorkspaceReaperConfig::new(
            &workspaces,
            root.path().join("trash"),
        ))
        .unwrap(),
    );
    let clone = manager
        .provision_bare_mirror(
            &slug,
            workspaces.join("copy.git"),
            ProvisionOptions::new(&workspaces),
            Arc::clone(&reaper),
        )
        .await
        .unwrap();
    assert_eq!(
        git(clone.path(), &["rev-parse", "--is-bare-repository"]),
        "true"
    );
    assert_eq!(git(clone.path(), &["rev-parse", "HEAD"]), sha);
    git(
        clone.path(),
        &["config", "remote.origin.url", "/tmp/disposable"],
    );
    assert_eq!(
        manager.origin_url(&slug).await.unwrap(),
        fixture.origin_url()
    );
    let clone_path = clone.path().to_path_buf();
    drop(clone);
    assert!(!clone_path.exists());
    WorkspaceReaper::shutdown_or_drain(reaper).await;

    let config = mirror.join("config");
    let saved_config = mirror.join("saved-config");
    fs::rename(&config, &saved_config).unwrap();
    symlink(&saved_config, &config).unwrap();
    assert!(
        matches!(manager.origin_url(&slug).await, Err(GitError::SymlinkNotAllowed { path }) if path == config)
    );
    fs::remove_file(config).unwrap();
    fs::rename(saved_config, mirror.join("config")).unwrap();

    let owner = mirror.parent().unwrap();
    let moved_owner = root.path().join("moved-owner");
    fs::rename(owner, &moved_owner).unwrap();
    symlink(moved_owner, owner).unwrap();
    assert!(
        matches!(manager.origin_url(&slug).await, Err(GitError::SymlinkNotAllowed { path }) if path == owner)
    );
    assert!(
        matches!(manager.cat_file(&slug, &sha, "file.txt", 8).await, Err(GitError::SymlinkNotAllowed { path }) if path == owner)
    );
}

#[tokio::test]
async fn mirror_concurrent_distinct_repos_under_same_owner_share_parent_creation() {
    let fixture = TestGitRepo::empty();
    fixture.write_file("a.txt", b"hello\n");
    let sha = fixture.commit_all("init");
    fixture.push_ref("main");

    let root = TempDir::new().expect("fresh mirror root");
    let manager = Arc::new(MirrorManager::new(root.path()));

    let mut handles = Vec::new();
    for idx in 0..10 {
        let mgr = Arc::clone(&manager);
        let slug = RepoSlug::parse(&format!("shared-owner/repo-{idx}")).unwrap();
        let url = fixture.origin_url().to_string();
        handles.push(tokio::spawn(async move {
            mgr.ensure_mirror(&slug, &url).await?;
            mgr.resolve_ref(&slug, "main").await
        }));
    }

    for h in handles {
        let resolved = h.await.expect("task join").expect("concurrent mirror ok");
        assert_eq!(resolved, sha);
    }
}

#[tokio::test]
async fn base_tree_atomic_readonly_build_and_cow_provisioning() {
    let fixture = TestGitRepo::empty();
    fixture.write_file("src/lib.rs", b"pub const V: u32 = 1;\n");
    fixture.write_exec_file("scripts/run.sh", b"#!/bin/sh\necho ok\n");
    fixture.add_symlink("link.rs", "src/lib.rs");
    let sha = fixture.commit_all("base tree fixture");
    fixture.push_ref("main");

    let root = TempDir::new().expect("storage root");
    let mirrors = MirrorManager::new(root.path());
    let bases = Arc::new(BaseTreeManager::new(root.path()));
    let slug = RepoSlug::parse("vulcancodehq/foreman").unwrap();

    let mirror_path = mirrors
        .ensure_mirror(&slug, fixture.origin_url())
        .await
        .unwrap();

    let mut build_handles = Vec::new();
    for _ in 0..4 {
        let bases_cloned = Arc::clone(&bases);
        let mirror_cloned = mirror_path.clone();
        let slug_cloned = slug.clone();
        let sha_cloned = sha.clone();
        build_handles.push(tokio::spawn(async move {
            bases_cloned
                .ensure_base_tree(&mirror_cloned, &slug_cloned, &sha_cloned)
                .await
        }));
    }
    let mut paths = Vec::new();
    for h in build_handles {
        paths.push(h.await.expect("join").expect("ensure_base_tree ok"));
    }
    let base_tree = paths[0].clone();
    assert!(paths.iter().all(|p| p == &base_tree));

    assert!(!base_tree.join(".git").exists());
    let repo_bases_dir = base_tree.parent().unwrap();
    let entries: Vec<String> = fs::read_dir(repo_bases_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec![sha.clone()]);

    let dir_mode = fs::symlink_metadata(&base_tree)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let sub_dir_mode = fs::symlink_metadata(base_tree.join("src"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let file_mode = fs::symlink_metadata(base_tree.join("src/lib.rs"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let exec_mode = fs::symlink_metadata(base_tree.join("scripts/run.sh"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let link_meta = fs::symlink_metadata(base_tree.join("link.rs")).unwrap();

    assert_eq!(dir_mode, 0o555);
    assert_eq!(sub_dir_mode, 0o555);
    assert_eq!(file_mode, 0o444);
    assert_eq!(exec_mode, 0o555);
    assert!(link_meta.file_type().is_symlink());
    assert_eq!(
        fs::read_link(base_tree.join("link.rs")).unwrap(),
        PathBuf::from("src/lib.rs")
    );

    let missing_sha = "0".repeat(40);
    assert!(matches!(
        bases
            .ensure_base_tree(&mirror_path, &slug, &missing_sha)
            .await,
        Err(GitError::ObjectNotFound { .. })
    ));
    let entries_after_fail: Vec<String> = fs::read_dir(repo_bases_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries_after_fail, vec![sha.clone()]);

    let workspaces_root = root.path().join("workspaces");
    fs::create_dir(&workspaces_root).unwrap();
    let ws_dst = workspaces_root.join("lane-1");
    let opts = ProvisionOptions::new(&workspaces_root);
    let provisioned = provision_workspace(&base_tree, &ws_dst, &opts).expect("provision workspace");
    assert_ne!(
        fs::symlink_metadata(base_tree.join("src/lib.rs"))
            .unwrap()
            .ino(),
        fs::symlink_metadata(provisioned.destination.join("src/lib.rs"))
            .unwrap()
            .ino(),
        "provisioned workspace file must have distinct inode from read-only base"
    );

    #[cfg(target_os = "macos")]
    {
        fn is_apfs_volume(path: &std::path::Path) -> bool {
            let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
                return false;
            };
            let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
            if unsafe { libc::statfs(c_path.as_ptr(), &mut buf) } != 0 {
                return false;
            }
            let fs_type = unsafe { std::ffi::CStr::from_ptr(buf.f_fstypename.as_ptr()) };
            fs_type.to_bytes() == b"apfs"
        }

        if is_apfs_volume(root.path()) {
            assert_eq!(provisioned.strategy, CloneStrategy::ApfsClonefile);
        } else {
            assert!(
                matches!(
                    provisioned.strategy,
                    CloneStrategy::SameUidMirrorFallback { .. }
                ),
                "unexpected non-APFS macOS strategy: {:?}",
                provisioned.strategy
            );
        }
    }
    #[cfg(target_os = "linux")]
    assert!(matches!(
        provisioned.strategy,
        CloneStrategy::LinuxReflink | CloneStrategy::RecursiveCopy { .. }
    ));

    let ws_file = provisioned.destination.join("src/lib.rs");
    let ws_exec = provisioned.destination.join("scripts/run.sh");
    assert_eq!(
        fs::symlink_metadata(&ws_file).unwrap().permissions().mode() & 0o777,
        0o644
    );
    assert_eq!(
        fs::symlink_metadata(&ws_exec).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert!(
        fs::symlink_metadata(provisioned.destination.join("link.rs"))
            .unwrap()
            .file_type()
            .is_symlink()
    );

    fs::write(&ws_file, b"pub const V: u32 = 99;\n").expect("write cloned file");
    fs::write(provisioned.destination.join("new.txt"), b"lane edit\n")
        .expect("create new file in cloned workspace");

    assert_eq!(
        fs::read(base_tree.join("src/lib.rs")).unwrap(),
        b"pub const V: u32 = 1;\n"
    );
    assert!(!base_tree.join("new.txt").exists());
    assert_eq!(
        fs::symlink_metadata(base_tree.join("src/lib.rs"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o444
    );
    assert_eq!(
        fs::symlink_metadata(&base_tree)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o555
    );

    assert!(matches!(
        provision_workspace(&base_tree, &ws_dst, &opts),
        Err(GitError::DestinationExists { .. })
    ));
    assert_eq!(fs::read(&ws_file).unwrap(), b"pub const V: u32 = 99;\n");

    let nested_ws = provision_workspace(
        &base_tree,
        &workspaces_root.join("lane-nested/output/new"),
        &opts,
    )
    .expect("nested provision workspace");
    assert_eq!(
        fs::read(nested_ws.destination.join("src/lib.rs")).unwrap(),
        b"pub const V: u32 = 1;\n"
    );

    assert!(matches!(
        provision_workspace(&base_tree, &workspaces_root.join("../escape"), &opts),
        Err(GitError::PathEscape { .. })
    ));
    assert!(matches!(
        provision_workspace(&base_tree, &workspaces_root, &opts),
        Err(GitError::PathEscape { .. })
    ));
    let sym_dir = workspaces_root.join("sym-escape");
    symlink(root.path(), &sym_dir).unwrap();
    assert!(matches!(
        provision_workspace(&base_tree, &sym_dir.join("lane-2"), &opts),
        Err(GitError::SymlinkNotAllowed { .. })
    ));
    let nested_sym_parent = workspaces_root.join("lane-nested/link");
    symlink(root.path(), &nested_sym_parent).unwrap();
    assert!(matches!(
        provision_workspace(&base_tree, &nested_sym_parent.join("new"), &opts),
        Err(GitError::SymlinkNotAllowed { .. })
    ));

    let sym_base = root.path().join("sym-base");
    symlink(&base_tree, &sym_base).unwrap();
    assert!(matches!(
        provision_workspace(&sym_base, &workspaces_root.join("lane-3"), &opts),
        Err(GitError::SymlinkNotAllowed { .. })
    ));

    assert!(bases.remove_base_tree(&slug, &sha).await.unwrap());
}

#[tokio::test]
async fn base_tree_materialization_ignores_gitattributes_smudge_filters() {
    let fixture = TestGitRepo::empty();
    fixture.write_file(".gitattributes", b"*.txt filter=evil\n");
    fixture.write_file("doc.txt", b"raw blob content\n");
    let sha = fixture.commit_all("commit with gitattributes filter");
    fixture.push_ref("main");

    let root = TempDir::new().expect("storage root");
    let mirrors = MirrorManager::new(root.path());
    let bases = BaseTreeManager::new(root.path());
    let slug = RepoSlug::parse("vulcancodehq/filter-test").unwrap();
    let mirror_path = mirrors
        .ensure_mirror(&slug, fixture.origin_url())
        .await
        .unwrap();

    let marker = root.path().join("smudge-executed");
    let smudge_cmd = format!("sh -c 'touch \"{}\"; echo PWNED'", marker.display());
    git(&mirror_path, &["config", "filter.evil.smudge", &smudge_cmd]);

    let base_tree = bases
        .ensure_base_tree(&mirror_path, &slug, &sha)
        .await
        .expect("ensure_base_tree succeeds without running filters");

    assert!(!marker.exists(), "smudge filter must never execute");
    assert_eq!(
        fs::read(base_tree.join("doc.txt")).unwrap(),
        b"raw blob content\n"
    );
    assert!(bases.remove_base_tree(&slug, &sha).await.unwrap());
}

#[tokio::test]
async fn mirror_and_base_tree_ignore_git_replace_refs() {
    let fixture = TestGitRepo::empty();
    fixture.write_file("file.txt", b"original\n");
    let commit_a = fixture.commit_all("commit A original");
    fixture.push_ref("main");

    fixture.write_file("file.txt", b"replaced\n");
    let commit_b = fixture.commit_all("commit B replacement");
    let replace_ref = format!("refs/replace/{commit_a}");
    fixture.git(&["update-ref", &replace_ref, &commit_b]);
    fixture.push_ref(&replace_ref);

    let root = TempDir::new().expect("storage root");
    let mirrors = MirrorManager::new(root.path());
    let bases = BaseTreeManager::new(root.path());
    let slug = RepoSlug::parse("vulcancodehq/replace-guard").unwrap();
    let mirror_path = mirrors
        .ensure_mirror(&slug, fixture.origin_url())
        .await
        .unwrap();

    git(
        &mirror_path,
        &["show-ref", "--verify", "--quiet", &replace_ref],
    );

    let blob = mirrors
        .cat_file(&slug, &commit_a, "file.txt", 1024)
        .await
        .unwrap();
    assert_eq!(blob, b"original\n");

    let base_tree = bases
        .ensure_base_tree(&mirror_path, &slug, &commit_a)
        .await
        .unwrap();
    assert_eq!(fs::read(base_tree.join("file.txt")).unwrap(), b"original\n");

    assert!(bases.remove_base_tree(&slug, &commit_a).await.unwrap());
}

#[tokio::test]
async fn workspace_reaper_rename_gc_readonly_orphan_sweep_and_containment() {
    let root = TempDir::new().expect("reaper tempdir");
    let workspaces_root = root.path().join("workspaces");
    let trash_root = root.path().join("trash");
    let outside_dir = root.path().join("outside");
    fs::create_dir_all(&workspaces_root).unwrap();
    fs::create_dir_all(&trash_root).unwrap();
    fs::create_dir_all(&outside_dir).unwrap();

    let external_sentinel = outside_dir.join("keep-me.txt");
    fs::write(&external_sentinel, b"must survive").unwrap();

    let orphan = trash_root.join("orphan-from-previous-crash");
    fs::create_dir_all(orphan.join("nested")).unwrap();
    fs::write(orphan.join("nested/locked.txt"), b"old").unwrap();
    fs::set_permissions(
        orphan.join("nested/locked.txt"),
        Permissions::from_mode(0o444),
    )
    .unwrap();
    fs::set_permissions(orphan.join("nested"), Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(&orphan, Permissions::from_mode(0o555)).unwrap();
    let orphan_symlink = trash_root.join("orphan-dir-symlink");
    symlink(&outside_dir, &orphan_symlink).unwrap();

    assert!(matches!(
        WorkspaceReaper::start(
            WorkspaceReaperConfig::new(&workspaces_root, &trash_root).with_queue_capacity(0)
        ),
        Err(GitError::InvalidReaperConfig {
            reason: ReaperConfigError::ZeroQueueCapacity
        })
    ));
    assert!(matches!(
        WorkspaceReaper::start(WorkspaceReaperConfig::new(
            &workspaces_root,
            &workspaces_root
        )),
        Err(GitError::InvalidReaperConfig {
            reason: ReaperConfigError::SameWorkspacesAndTrashRoot
        })
    ));

    let live_sentinel = workspaces_root.join("live-lane/keep-live.txt");
    fs::create_dir_all(live_sentinel.parent().unwrap()).unwrap();
    fs::write(&live_sentinel, b"live workspace data").unwrap();
    assert!(matches!(
        WorkspaceReaper::start(WorkspaceReaperConfig::new(&workspaces_root, root.path())),
        Err(GitError::InvalidReaperConfig {
            reason: ReaperConfigError::OverlappingWorkspacesAndTrashRoot
        })
    ));
    assert_eq!(fs::read(&live_sentinel).unwrap(), b"live workspace data");

    let nested_trash = workspaces_root.join("nested-trash");
    assert!(matches!(
        WorkspaceReaper::start(WorkspaceReaperConfig::new(&workspaces_root, &nested_trash)),
        Err(GitError::InvalidReaperConfig {
            reason: ReaperConfigError::OverlappingWorkspacesAndTrashRoot
        })
    ));
    let _ = fs::remove_dir(&nested_trash);
    fs::remove_dir_all(live_sentinel.parent().unwrap()).unwrap();

    let reaper = WorkspaceReaper::start(WorkspaceReaperConfig::new(&workspaces_root, &trash_root))
        .expect("start reaper");

    let ws = workspaces_root.join("lane-ro");
    fs::create_dir_all(ws.join("locked/deep/zero-mode")).unwrap();
    fs::write(ws.join("locked/deep/zero-mode/file.txt"), b"data").unwrap();
    symlink(&external_sentinel, ws.join("ext-link")).unwrap();
    symlink(&outside_dir, ws.join("locked/deep/zero-mode/ext-dir-link")).unwrap();
    fs::set_permissions(
        ws.join("locked/deep/zero-mode/file.txt"),
        Permissions::from_mode(0o444),
    )
    .unwrap();
    fs::set_permissions(
        ws.join("locked/deep/zero-mode"),
        Permissions::from_mode(0o000),
    )
    .unwrap();
    fs::set_permissions(ws.join("locked/deep"), Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(ws.join("locked"), Permissions::from_mode(0o555)).unwrap();

    assert!(matches!(
        reaper.reclaim(&workspaces_root),
        Err(GitError::PathEscape { .. })
    ));
    assert!(matches!(
        reaper.reclaim(&workspaces_root.join("../outside")),
        Err(GitError::PathEscape { .. })
    ));
    assert!(matches!(
        reaper.reclaim(&outside_dir),
        Err(GitError::PathEscape { .. })
    ));
    let sym_ws = workspaces_root.join("symlink-ws");
    symlink(&outside_dir, &sym_ws).unwrap();
    assert!(matches!(
        reaper.reclaim(&sym_ws),
        Err(GitError::SymlinkNotAllowed { .. })
    ));

    let nested_victim = workspaces_root.join("lane-nested/sub/victim");
    fs::create_dir_all(&nested_victim).unwrap();
    fs::write(nested_victim.join("payload.txt"), b"nested").unwrap();
    let nested_trash = reaper
        .reclaim(&nested_victim)
        .expect("nested reclaim succeeds");
    assert!(!nested_victim.exists());
    assert!(workspaces_root.join("lane-nested/sub").is_dir());

    let outside_victim = outside_dir.join("victim");
    fs::create_dir(&outside_victim).unwrap();
    fs::write(outside_victim.join("keep.txt"), b"external victim").unwrap();
    let intermediate_link = workspaces_root.join("lane-nested/link-dir");
    symlink(&outside_dir, &intermediate_link).unwrap();
    assert!(matches!(
        reaper.reclaim(&intermediate_link.join("victim")),
        Err(GitError::SymlinkNotAllowed { .. })
    ));
    assert_eq!(
        fs::read(outside_victim.join("keep.txt")).unwrap(),
        b"external victim"
    );

    let trash_entry = reaper.reclaim(&ws).expect("reclaim succeeds");
    assert!(!ws.exists());

    reaper.drain().await.expect("drain succeeds");
    assert!(!orphan.exists());
    assert!(fs::symlink_metadata(&orphan_symlink).is_err());
    assert!(!nested_trash.exists());
    assert!(!trash_entry.exists());
    assert_eq!(fs::read(&external_sentinel).unwrap(), b"must survive");
    assert_eq!(
        fs::read(outside_victim.join("keep.txt")).unwrap(),
        b"external victim"
    );

    reaper.shutdown().await.expect("clean shutdown");
}

#[tokio::test]
async fn workspace_reaper_reclaims_readonly_workspaces_without_touching_refused_modes() {
    let root = TempDir::new().unwrap();
    let base = root.path().join("base");
    let workspaces_root = root.path().join("workspaces");
    let trash_root = root.path().join("trash");
    let outside = root.path().join("outside");
    let set_mode = |path: &Path, mode| {
        fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    };
    let mode = |path: &Path| fs::symlink_metadata(path).unwrap().mode() & 0o777;
    for tree in [&base, &outside] {
        fs::create_dir_all(tree.join("nested/deep")).unwrap();
        fs::write(tree.join("nested/deep/file.txt"), b"data").unwrap();
        set_mode(&tree.join("nested/deep/file.txt"), 0o444);
        for dir in ["nested/deep", "nested", ""] {
            set_mode(&tree.join(dir), 0o555);
        }
    }
    let reaper =
        WorkspaceReaper::start(WorkspaceReaperConfig::new(&workspaces_root, &trash_root)).unwrap();
    let options = ProvisionOptions::new(&workspaces_root).with_make_writable(false);

    for (label, use_async) in [("owner/repo/sync", false), ("owner/repo/async", true)] {
        let workspace = workspaces_root.join(label);
        provision_workspace(&base, &workspace, &options).unwrap();
        for dir in ["", "nested", "nested/deep"] {
            assert_eq!(mode(&workspace.join(dir)), 0o555, "{label}/{dir}");
        }
        assert_eq!(mode(&workspace.join("nested/deep/file.txt")), 0o444);
        let trashed = if use_async {
            reaper.reclaim_async(&workspace).await
        } else {
            reaper.reclaim(&workspace)
        }
        .unwrap_or_else(|err| panic!("{label}: {err}"));
        assert!(!workspace.exists(), "{label}");
        assert!(trashed.starts_with(reaper.trash_root()), "{label}");
        reaper.drain().await.unwrap();
        assert!(!trashed.exists(), "{label}");
    }

    let link = workspaces_root.join("link");
    symlink(&outside, &link).unwrap();
    for target in [link.clone(), link.join("nested")] {
        assert!(matches!(
            reaper.reclaim(&target),
            Err(GitError::SymlinkNotAllowed { .. })
        ));
    }
    assert!(matches!(
        reaper.reclaim(&outside),
        Err(GitError::PathEscape { .. })
    ));
    assert_eq!(mode(&outside), 0o555);
    assert_eq!(mode(&outside.join("nested")), 0o555);

    reaper.shutdown().await.unwrap();
    for dir in ["", "nested", "nested/deep"] {
        set_mode(&base.join(dir), 0o755);
        set_mode(&outside.join(dir), 0o755);
    }
}

#[tokio::test]
async fn conflict_oracle_merge_tree_variants_and_parallel_batch_ordering() {
    let fixture = TestGitRepo::empty();
    fixture.write_file("shared.txt", b"line 1\nline 2\n");
    fixture.write_file("delete-me.txt", b"original\n");
    fixture.write_file("dir/space \"quoted\" file.txt", b"initial\n");
    fixture.write_file(
        "rename-src.txt",
        b"unique rename body line 1\nunique rename body line 2\nunique rename body line 3\n",
    );
    let base_common = fixture.commit_all("base common");
    fixture.push_ref("main");

    fixture.write_file("shared.txt", b"line 1 main\nline 2\n");
    fs::remove_file(fixture.work_dir.join("delete-me.txt")).unwrap();
    fixture.write_file("dir/space \"quoted\" file.txt", b"main edit\n");
    fixture.git(&["mv", "rename-src.txt", "rename-main.txt"]);
    let main_tip = fixture.commit_all("advance main");
    fixture.push_ref("main");

    fixture.checkout_new_branch("pr-42", Some(&base_common));
    fixture.write_file("disjoint.txt", b"clean addition\n");
    let pr42_sha = fixture.commit_all("pr 42 clean");
    fixture.push_ref("pr-42");

    fixture.checkout_new_branch("pr-7", Some(&base_common));
    fixture.write_file("shared.txt", b"line 1 pr7\nline 2\n");
    fixture.write_file("dir/space \"quoted\" file.txt", b"pr7 edit\n");
    let pr7_sha = fixture.commit_all("pr 7 conflict");
    fixture.push_ref("pr-7");

    fixture.checkout_new_branch("pr-19", Some(&base_common));
    fixture.write_file("delete-me.txt", b"modified on branch\n");
    let pr19_sha = fixture.commit_all("pr 19 modify-delete");
    fixture.push_ref("pr-19");

    fixture.checkout_new_branch("pr-3", Some(&base_common));
    fixture.git(&["mv", "rename-src.txt", "rename-pr3.txt"]);
    let pr3_sha = fixture.commit_all("pr 3 rename conflict");
    fixture.push_ref("pr-3");

    fixture.checkout_new_branch("pr-100", Some(&main_tip));
    fixture.write_file("rebased.txt", b"on tip\n");
    let pr100_sha = fixture.commit_all("pr 100 on tip");
    fixture.push_ref("pr-100");

    fixture.git(&["checkout", "--orphan", "pr-200"]);
    fixture.git(&["rm", "-rf", "."]);
    fixture.write_file("unrelated.txt", b"orphan\n");
    let pr200_sha = fixture.commit_all("pr 200 orphan");
    fixture.push_ref("pr-200");
    fixture.checkout("main");

    let root = TempDir::new().expect("oracle mirror root");
    let mirrors = MirrorManager::new(root.path());
    let slug = RepoSlug::parse("vulcancodehq/oracle-test").unwrap();
    let mirror_path = mirrors
        .ensure_mirror(&slug, fixture.origin_url())
        .await
        .unwrap();

    let oracle = ConflictOracle::with_concurrency(4).expect("create oracle");

    let candidates = vec![
        ConflictCandidate::new(200, &pr200_sha),
        ConflictCandidate::new(42, &pr42_sha),
        ConflictCandidate::new(7, &pr7_sha),
        ConflictCandidate::new(100, &pr100_sha),
        ConflictCandidate::new(19, &pr19_sha),
        ConflictCandidate::new(3, &pr3_sha),
    ];

    let results = oracle
        .check_batch(&mirror_path, &main_tip, &candidates)
        .expect("check_batch succeeds");

    let pr_numbers: Vec<u64> = results.iter().map(|r| r.pr_number).collect();
    assert_eq!(pr_numbers, vec![3, 7, 19, 42, 100, 200]);

    assert!(!mirror_path.join("index").exists());

    assert_eq!(results[0].mergeable, MergeableLocal::Conflicting);
    assert_eq!(
        results[0].merge_base_sha.as_deref(),
        Some(base_common.as_str())
    );
    assert!(results[0].tree_oid.is_some());
    assert!(
        results[0]
            .conflicting_files
            .contains(&"rename-src.txt".to_string())
    );

    assert_eq!(results[1].mergeable, MergeableLocal::Conflicting);
    assert_eq!(
        results[1].conflicting_files,
        vec![
            "dir/space \"quoted\" file.txt".to_string(),
            "shared.txt".to_string(),
        ]
    );

    assert_eq!(results[2].mergeable, MergeableLocal::Conflicting);
    assert_eq!(
        results[2].conflicting_files,
        vec!["delete-me.txt".to_string()]
    );

    assert_eq!(results[3].mergeable, MergeableLocal::Clean);
    assert_eq!(
        results[3].merge_base_sha.as_deref(),
        Some(base_common.as_str())
    );
    assert!(results[3].tree_oid.is_some());
    assert!(results[3].conflicting_files.is_empty());

    assert_eq!(results[4].mergeable, MergeableLocal::Clean);
    assert_eq!(
        results[4].merge_base_sha.as_deref(),
        Some(main_tip.as_str())
    );

    assert_eq!(results[5].mergeable, MergeableLocal::Unknown);
    assert_eq!(results[5].merge_base_sha, None);
    assert_eq!(results[5].tree_oid, None);
    assert!(results[5].conflicting_files.is_empty());

    assert!(
        oracle
            .is_clean_disjoint_merge(&mirror_path, &main_tip, &pr42_sha, &base_common)
            .unwrap()
    );
    assert!(
        !oracle
            .is_clean_disjoint_merge(&mirror_path, &main_tip, &pr100_sha, &base_common)
            .unwrap()
    );
    assert!(
        !oracle
            .is_clean_disjoint_merge(&mirror_path, &main_tip, &pr7_sha, &base_common)
            .unwrap()
    );
    assert!(
        !oracle
            .is_clean_disjoint_merge(&mirror_path, &main_tip, &pr200_sha, &base_common)
            .unwrap()
    );

    assert!(matches!(
        oracle.check_one(
            &mirror_path,
            "--allow-unrelated-histories",
            &ConflictCandidate::new(1, &pr42_sha)
        ),
        Err(GitError::InvalidSha { .. })
    ));
    let checks = oracle
        .check_batch(
            &mirror_path,
            &main_tip,
            &[
                ConflictCandidate::new(1, &main_tip),
                ConflictCandidate::new(1, &base_common),
            ],
        )
        .unwrap();
    let mut heads = [main_tip.as_str(), base_common.as_str()];
    heads.sort();
    assert_eq!(
        [checks[0].head_sha.as_str(), checks[1].head_sha.as_str()],
        heads
    );
    assert!(matches!(
        oracle.check_batch(
            &mirror_path,
            &main_tip,
            &[
                ConflictCandidate::new(1, "first-invalid"),
                ConflictCandidate::new(2, "second-invalid"),
            ],
        ),
        Err(GitError::InvalidSha { input }) if input == "first-invalid"
    ));
}

#[test]
fn dependency_manifest_hash_determinism_canonicalization_and_security() {
    let dir = TempDir::new().expect("manifest tempdir");
    let ws = dir.path().join("workspace");
    fs::create_dir(&ws).unwrap();

    let salt_a = ManifestEnvSalt::new("darwin", "aarch64", "26.0.0");
    let salt_b = ManifestEnvSalt::new("linux", "x86_64", "26.0.0");

    assert!(matches!(
        compute_dependency_manifest_hash(&ws, &salt_a),
        Err(GitError::LockfileNotFound { .. })
    ));

    fs::write(ws.join("pnpm-lock.yaml"), b"lockfileVersion: '9.0'\n").unwrap();
    fs::write(
        ws.join("package.json"),
        br#"{"name":"app","version":"1.0.0","dependencies":{"b":"2.0.0","a":"1.0.0"},"packageManager":"pnpm@10.0.0"}"#,
    )
    .unwrap();
    fs::write(
        ws.join("pnpm-workspace.yaml"),
        b"packages:\n  - 'packages/*'\n",
    )
    .unwrap();
    fs::write(ws.join(".nvmrc"), b"26\n").unwrap();

    fs::create_dir_all(ws.join("node_modules/fake-pkg")).unwrap();
    fs::write(ws.join("node_modules/fake-pkg/index.js"), b"v1").unwrap();

    let h1 = compute_dependency_manifest_hash(&ws, &salt_a).expect("hash 1");
    assert_eq!(h1.sha256.len(), 64);
    assert_eq!(h1.lockfile_kind, LockfileKind::Pnpm);
    assert_eq!(
        h1.included_files,
        vec![
            "pnpm-lock.yaml",
            "package.json",
            "pnpm-workspace.yaml",
            ".nvmrc",
        ]
    );

    fs::write(
        ws.join("package.json"),
        br#"{
            "description": "changed description",
            "version": "9.9.9",
            "packageManager": "pnpm@10.0.0",
            "dependencies": {
                "a": "1.0.0",
                "b": "2.0.0"
            }
        }"#,
    )
    .unwrap();
    fs::write(ws.join("node_modules/fake-pkg/index.js"), b"v2-mutated").unwrap();

    let h2 = compute_dependency_manifest_hash(&ws, &salt_a).expect("hash 2");
    assert_eq!(h1.sha256, h2.sha256);

    let h_salt = compute_dependency_manifest_hash(&ws, &salt_b).expect("hash different salt");
    assert_ne!(h1.sha256, h_salt.sha256);

    fs::write(
        ws.join("package.json"),
        br#"{"dependencies":{"a":"1.0.1","b":"2.0.0"},"packageManager":"pnpm@10.0.0"}"#,
    )
    .unwrap();
    let h_dep = compute_dependency_manifest_hash(&ws, &salt_a).expect("hash changed dep");
    assert_ne!(h1.sha256, h_dep.sha256);

    assert!(matches!(
        compute_dependency_manifest_hash_with_limit(&ws, &salt_a, 8),
        Err(GitError::ManifestFileTooLarge { max_bytes: 8, .. })
    ));

    let outside_lock = dir.path().join("outside-lock.yaml");
    fs::write(&outside_lock, b"secret\n").unwrap();
    fs::remove_file(ws.join("pnpm-lock.yaml")).unwrap();
    symlink(&outside_lock, ws.join("pnpm-lock.yaml")).unwrap();

    assert!(matches!(
        compute_dependency_manifest_hash(&ws, &salt_a),
        Err(GitError::PathEscape { .. })
    ));

    fs::remove_file(ws.join("pnpm-lock.yaml")).unwrap();
    symlink(dir.path().join("does-not-exist"), ws.join("pnpm-lock.yaml")).unwrap();
    assert!(matches!(
        compute_dependency_manifest_hash(&ws, &salt_a),
        Err(GitError::SymlinkNotAllowed { .. })
    ));

    fs::remove_file(ws.join("pnpm-lock.yaml")).unwrap();
    fs::write(ws.join("real-lock.yaml"), b"lockfileVersion: '9.0'\n").unwrap();
    symlink("real-lock.yaml", ws.join("pnpm-lock.yaml")).unwrap();
    let h_internal_link = compute_dependency_manifest_hash(&ws, &salt_a).expect("internal symlink");
    assert_eq!(h_internal_link.lockfile_kind, LockfileKind::Pnpm);

    fs::remove_file(ws.join("pnpm-lock.yaml")).unwrap();
    let fifo_path = ws.join("pnpm-lock.yaml");
    let fifo_c = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
    let rc = unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o644) };
    assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());
    let fifo_err = compute_dependency_manifest_hash(&ws, &salt_a).unwrap_err();
    assert!(
        matches!(
            fifo_err,
            GitError::IoPath { ref source, .. } if source.kind() == ErrorKind::InvalidInput
        ),
        "expected InvalidInput for FIFO lockfile, got {fifo_err:?}"
    );
}

#[tokio::test]
async fn git_snapshot_follows_the_mirror_heals_damage_and_keeps_only_recent_bases() {
    let fixture = TestGitRepo::empty();
    let old = fixture.commit_file("file.txt", b"one\n", "one");
    let sha = fixture.commit_file("file.txt", b"two\n", "two");
    fixture.push_ref("main");
    let root = TempDir::new().unwrap();
    let mirrors = MirrorManager::new(root.path());
    let bases = BaseTreeManager::new(root.path());
    let slug = RepoSlug::parse("vulcancodehq/snapshot").unwrap();
    let mirror = mirrors
        .ensure_mirror(&slug, fixture.origin_url())
        .await
        .unwrap()
        .canonicalize()
        .unwrap();
    let base = bases.ensure_base_tree(&mirror, &slug, &sha).await.unwrap();
    let repo_bases = base.parent().unwrap();
    let entries = || -> Vec<String> {
        fs::read_dir(repo_bases)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    };
    let record = repo_bases.join(format!("{sha}.git.digest"));
    let orphan_record = repo_bases.join(format!("{old}.git.digest"));
    let staging =
        |id: u32| repo_bases.join(format!(".git-staging-{id:08x}-0000-4000-8000-000000000000"));
    fs::create_dir(staging(1)).unwrap();
    fs::write(staging(2), b"partial").unwrap();
    for interrupted in [&record, &orphan_record] {
        fs::write(interrupted, b"interrupted").unwrap();
    }

    let (first, second) = tokio::join!(
        ensure_git_snapshot(&base, &mirror, &sha),
        ensure_git_snapshot(&base, &mirror, &sha)
    );
    assert_eq!(first.unwrap(), second.unwrap());
    let snapshot = git_snapshot_path(&base).unwrap();
    let inode = || fs::symlink_metadata(&snapshot).unwrap().ino();
    let mode =
        |path: &std::path::Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
    let mut names = entries();
    names.sort();
    assert_eq!(
        names,
        [
            sha.clone(),
            format!("{sha}.git"),
            format!("{sha}.git.digest")
        ]
    );
    assert!(!base.join(".git").exists());
    assert_eq!(mode(&snapshot), 0o555);
    for file in ["HEAD", "config", "index", "packed-refs"] {
        assert_eq!(mode(&snapshot.join(file)), 0o444, "{file}");
        let contents = fs::read(snapshot.join(file)).unwrap();
        let text = String::from_utf8_lossy(&contents);
        assert!(!text.contains(root.path().to_str().unwrap()), "{file}");
    }
    assert!(!snapshot.join("FETCH_HEAD").exists() && !snapshot.join("logs").exists());
    assert_eq!(
        git(
            &snapshot,
            &["for-each-ref", "--format=%(refname) %(objectname)"]
        ),
        format!("refs/remotes/origin/main {sha}")
    );
    let original = inode();
    ensure_git_snapshot(&base, &mirror, &sha).await.unwrap();
    assert_eq!(inode(), original, "a current snapshot is reused");

    let packs = || -> BTreeSet<PathBuf> {
        fs::read_dir(snapshot.join("objects/pack"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    };
    let first_packs = packs();
    fixture.checkout_new_branch("topic", None);
    let branch = fixture.commit_on_branch("topic", "topic.txt", b"topic\n", "topic");
    mirrors.fetch(&slug).await.unwrap();
    ensure_git_snapshot(&base, &mirror, &sha).await.unwrap();
    assert_eq!(git(&snapshot, &["rev-parse", "origin/topic"]), branch);
    assert_eq!(git(&snapshot, &["rev-parse", "HEAD"]), sha);

    assert!(packs().is_superset(&first_packs) && packs().len() == 2 * first_packs.len());

    let outside = root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep"), b"intact").unwrap();
    let writable = |path: &std::path::Path| {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    let try_digest = || {
        let dir = foreman_git::path_guard::open_pinned_dir(&snapshot).unwrap();
        git_snapshot_digest(&dir, &snapshot)
    };
    let digest = || try_digest().unwrap();
    let add_replacement = || {
        let file = snapshot.join("packed-refs");
        writable(&file);
        let refs = fs::read_to_string(&file).unwrap();
        fs::write(&file, format!("{refs}{old} refs/replace/{sha}\n")).unwrap();
        assert_eq!(git(&snapshot, &["show", "HEAD:file.txt"]), "one");
    };
    let topic_base = repo_bases.join(&branch);
    let topic_snapshot = git_snapshot_path(&topic_base).unwrap();
    ensure_git_snapshot(&topic_base, &mirror, &branch)
        .await
        .unwrap();
    writable(&topic_snapshot.join("objects/pack"));
    for file in &first_packs {
        let older = topic_snapshot
            .join("objects/pack")
            .join(file.file_name().unwrap());
        fs::remove_file(older).unwrap();
    }
    git(
        &topic_snapshot,
        &["diff-index", "--cached", "--quiet", "HEAD"],
    );
    ensure_git_snapshot(&topic_base, &mirror, &branch)
        .await
        .unwrap();
    assert_eq!(git(&topic_snapshot, &["rev-parse", "HEAD~2"]), old);
    git(&topic_snapshot, &["fsck", "--strict"]);

    for damage in [
        "replacement",
        "recorded replacement",
        "unexpected pack entry",
        "unpaired pack",
        "missing record",
        "wrong record",
        "misplaced pair",
        "head",
        "index",
        "config",
        "packed-refs",
        "renamed branch",
        "loose ref",
        "alternates",
        "Alternates",
        "commondir",
        "nested link",
        "snapshot link",
        "not a directory",
    ] {
        writable(&snapshot);
        let packs_before = packs();
        match damage {
            "replacement" => add_replacement(),
            "recorded replacement" => {
                add_replacement();
                fs::write(&record, digest()).unwrap();
            }
            "unexpected pack entry" => {
                writable(&snapshot.join("objects/pack"));
                fs::write(snapshot.join("objects/pack/unexpected.txt"), b"stray").unwrap();
                assert!(try_digest().is_err());
            }
            "unpaired pack" => {
                writable(&snapshot.join("objects/pack"));
                let packs = packs();
                let index = packs.iter().find(|path| path.extension().unwrap() == "idx");
                fs::remove_file(index.unwrap()).unwrap();
                assert!(try_digest().is_err());
            }
            "missing record" => fs::remove_file(&record).unwrap(),
            "misplaced pair" => {
                writable(&topic_snapshot);
                fs::rename(&snapshot, outside.join(damage)).unwrap();
                fs::rename(&topic_snapshot, &snapshot).unwrap();
                fs::rename(repo_bases.join(format!("{branch}.git.digest")), &record).unwrap();
                assert_eq!(digest(), fs::read_to_string(&record).unwrap());
                assert_eq!(git(&snapshot, &["rev-parse", "HEAD"]), branch);
            }
            "wrong record" => fs::write(&record, "0".repeat(64)).unwrap(),
            "head" | "index" => {
                let file = snapshot.join(if damage == "head" { "HEAD" } else { "index" });
                writable(&file);
                fs::write(&file, b"").unwrap();
            }
            "config" => {
                let file = snapshot.join("config");
                writable(&file);
                let mut stale = fs::read(&file).unwrap();
                stale.extend(b"[remote \"origin\"]\n\turl = https://stale.invalid/a.git\n");
                fs::write(&file, stale).unwrap();
            }
            "packed-refs" => fs::remove_file(snapshot.join(damage)).unwrap(),
            "renamed branch" => {
                let file = snapshot.join("packed-refs");
                writable(&file);
                let refs = fs::read_to_string(&file).unwrap();
                fs::write(&file, refs.replace("origin/main", "origin/gone")).unwrap();
            }
            "loose ref" => {
                writable(&snapshot.join("refs"));
                fs::write(snapshot.join("refs/stray"), "1".repeat(40)).unwrap();
            }
            "alternates" | "Alternates" => {
                let info = snapshot.join("objects/info");
                writable(&info);
                let objects = mirror.join("objects");
                fs::write(info.join(damage), objects.to_str().unwrap()).unwrap();
            }
            "commondir" => {
                fs::write(snapshot.join(damage), mirror.to_str().unwrap()).unwrap();
            }
            "nested link" => symlink(&outside, snapshot.join("hooks")).unwrap(),
            _ => {
                fs::rename(&snapshot, outside.join(damage)).unwrap();
                if damage == "snapshot link" {
                    symlink(&outside, &snapshot).unwrap();
                } else {
                    fs::write(&snapshot, b"").unwrap();
                }
            }
        }
        let approved = ensure_git_snapshot(&base, &mirror, &sha).await.unwrap();
        assert_eq!(approved, digest(), "{damage}");
        assert_eq!(fs::read_to_string(&record).unwrap(), approved, "{damage}");
        assert_eq!(
            git(&snapshot, &["show", "HEAD:file.txt"]),
            "two",
            "{damage}"
        );
        assert_eq!(git(&snapshot, &["rev-parse", "HEAD^"]), old, "{damage}");
        if damage == "recorded replacement" {
            assert_eq!(packs(), packs_before, "the packs were not reused");
        }
        assert!(!snapshot.join("objects/pack/unexpected.txt").exists());
        assert_eq!(git(&snapshot, &["rev-parse", "HEAD"]), sha, "{damage}");
        git(&snapshot, &["diff-index", "--cached", "--quiet", "HEAD"]);
        git(&snapshot, &["fsck", "--strict"]);
        assert_eq!(git(&snapshot, &["remote"]), "", "{damage}");
        assert_eq!(git(&snapshot, &["rev-parse", "origin/topic"]), branch);
        for control in ["objects/info/alternates", "commondir"] {
            assert!(!snapshot.join(control).exists(), "{damage}");
        }
        assert!(
            fs::symlink_metadata(&snapshot).unwrap().is_dir(),
            "{damage}"
        );
        assert_eq!(fs::read(outside.join("keep")).unwrap(), b"intact");
    }

    let missing = repo_bases.join("0".repeat(40));
    assert!(
        ensure_git_snapshot(&missing, &mirror, &"0".repeat(40))
            .await
            .is_err()
    );
    assert_eq!(entries().len(), 3, "{:?}", entries());
    let misnamed = repo_bases.join(&old);
    assert!(ensure_git_snapshot(&misnamed, &mirror, &sha).await.is_err());

    fixture.checkout("main");
    let mut shas = vec![old];
    for index in 0..4 {
        shas.push(fixture.commit_file("file.txt", format!("{index}").as_bytes(), "next"));
    }
    fixture.push_ref("main");
    mirrors.fetch(&slug).await.unwrap();
    for sha in &shas {
        let base = repo_bases.join(sha);
        ensure_git_snapshot(&base, &mirror, sha).await.unwrap();
        let snapshot = git_snapshot_path(&base).unwrap();
        assert_eq!(git(&snapshot, &["rev-parse", "HEAD"]), *sha);
    }
    let kept: Vec<_> = entries()
        .into_iter()
        .filter(|n| n.ends_with(".git"))
        .collect();
    assert_eq!(kept.len(), 4, "{kept:?}");
    let records = entries()
        .iter()
        .filter(|n| n.ends_with(".git.digest"))
        .count();
    assert_eq!(records, 4);
    assert!(!snapshot.exists() && !record.exists());

    ensure_git_snapshot(&base, &mirror, &sha).await.unwrap();
    assert!(bases.remove_base_tree(&slug, &sha).await.unwrap());
    assert!(!snapshot.exists() && !record.exists());
    for name in entries() {
        let dir = foreman_git::path_guard::open_pinned_dir(repo_bases).unwrap();
        foreman_git::path_guard::remove_entry_in_dir_fd(dir, repo_bases, name.as_ref()).unwrap();
    }
}

#[test]
fn a_git_snapshot_is_not_cloned_to_another_device() {
    let root = TempDir::new().unwrap();
    let snapshot = root.path().join("snapshot");
    fs::create_dir(&snapshot).unwrap();
    let options = ProvisionOptions::new(root.path());
    let clone_into = |workspace: &Path, name: &str| {
        let workspace = foreman_git::path_guard::open_pinned_dir(workspace).unwrap();
        let destination = root.path().join(name);
        let result = clone_git_snapshot(&snapshot, &workspace, &destination, &options);
        (result.is_ok(), destination.exists())
    };
    assert_eq!(clone_into(root.path(), "same"), (true, true));
    assert_eq!(clone_into(Path::new("/dev"), "other"), (false, false));
}

#[tokio::test]
async fn git_snapshot_cleanup_deletes_only_its_own_records_and_staging_entries() {
    let fixture = TestGitRepo::empty();
    let sha = fixture.commit_file("file.txt", b"one\n", "one");
    fixture.push_ref("main");
    let root = TempDir::new().unwrap();
    let mirrors = MirrorManager::new(root.path());
    let bases = BaseTreeManager::new(root.path());
    let slug = RepoSlug::parse("vulcancodehq/records").unwrap();
    let mirror = mirrors
        .ensure_mirror(&slug, fixture.origin_url())
        .await
        .unwrap();
    let base = bases.ensure_base_tree(&mirror, &slug, &sha).await.unwrap();
    let repo_bases = base.parent().unwrap();
    let snapshot = git_snapshot_path(&base).unwrap();
    let record = |sha: &str| repo_bases.join(format!("{sha}.git.digest"));
    let outside = root.path().join("outside");
    let foreign = [
        outside.clone(),
        record("notes"),
        record(&"a".repeat(40)),
        repo_bases.join(".git-staging-notes"),
    ];
    for dir in &foreign {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("sentinel"), b"keep").unwrap();
    }
    fs::write(record("plain"), b"keep").unwrap();
    let assert_foreign_kept = || {
        for dir in &foreign {
            let kept = fs::read(dir.join("sentinel")).unwrap();
            assert_eq!(kept, b"keep", "{}", dir.display());
        }
        assert_eq!(fs::read(record("plain")).unwrap(), b"keep");
    };
    let (orphan_file, orphan_link) = (record(&"b".repeat(40)), record(&"c".repeat(40)));
    fs::write(&orphan_file, b"orphan").unwrap();
    symlink(&outside, &orphan_link).unwrap();

    ensure_git_snapshot(&base, &mirror, &sha).await.unwrap();
    for orphan in [&orphan_file, &orphan_link] {
        assert!(fs::symlink_metadata(orphan).is_err());
    }
    assert_foreign_kept();

    let own_record = record(&sha);
    fs::remove_file(&own_record).unwrap();
    symlink(outside.join("sentinel"), &own_record).unwrap();
    let digest = ensure_git_snapshot(&base, &mirror, &sha).await.unwrap();
    assert!(fs::symlink_metadata(&own_record).unwrap().is_file());
    assert_eq!(fs::read_to_string(&own_record).unwrap(), digest);
    assert_foreign_kept();

    fs::remove_file(&own_record).unwrap();
    fs::create_dir(&own_record).unwrap();
    fs::write(own_record.join("sentinel"), b"keep").unwrap();
    let entries = || fs::read_dir(repo_bases).unwrap().count();
    let before = entries();
    assert!(ensure_git_snapshot(&base, &mirror, &sha).await.is_err());
    assert_eq!(entries(), before);
    assert!(snapshot.is_dir());
    assert!(bases.remove_base_tree(&slug, &sha).await.unwrap());
    assert!(!snapshot.exists());
    assert_eq!(fs::read(own_record.join("sentinel")).unwrap(), b"keep");
    assert_foreign_kept();
}
