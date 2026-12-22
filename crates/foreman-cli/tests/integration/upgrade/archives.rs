use super::*;

#[test]
fn validation_rejects_malformed_repo_release_paths_root_and_unsupported_targets() {
    for good in ["vulcancodehq/foreman", "a_b-1.2/c.d-3_4"] {
        assert!(validate_repo(good).is_ok(), "should accept {good}");
    }
    for bad in [
        "",
        "onlyone",
        "a/b/c",
        "/repo",
        "owner/",
        "./repo",
        "owner/..",
        "../repo",
        "-owner/repo",
        "owner/-repo",
        "owner/bad space",
        "owner/bad;cmd",
    ] {
        assert!(validate_repo(bad).is_err(), "should reject {bad:?}");
    }

    for (raw, expected) in [("0.266.6", "0.266.6"), ("v1.2.3", "1.2.3")] {
        assert_eq!(normalize_release_flag(raw).unwrap(), expected);
    }
    for bad in [
        "",
        "vv1.2.3",
        "1.2",
        "1.2.3.4",
        "1.2.3-rc1",
        "v1.2.x",
        "latest",
    ] {
        assert!(
            normalize_release_flag(bad).is_err(),
            "should reject {bad:?}"
        );
    }

    assert!(validate_absolute_path("--prefix", Path::new("relative/path")).is_err());
    assert!(validate_absolute_path("--prefix", Path::new("/usr/local/../etc")).is_err());
    assert!(validate_absolute_path("--prefix", Path::new("/")).is_err());
    assert!(validate_absolute_path("--releases-dir", Path::new("/")).is_err());
    assert!(validate_absolute_path("--prefix", Path::new("/usr/local")).is_ok());

    assert_eq!(
        resolve_releases_dir(None, Some(Path::new("/a/../b")), Some(Path::new("/home/u"))).unwrap(),
        Some(PathBuf::from("/home/u/.local/share/vulcancode/releases"))
    );
    assert_eq!(
        resolve_releases_dir(None, None, Some(Path::new("/home/../u"))).unwrap(),
        None
    );

    assert_eq!(
        detect_target_from("macos", "aarch64").unwrap(),
        "aarch64-apple-darwin"
    );
    assert_eq!(
        detect_target_from("linux", "x86_64").unwrap(),
        "x86_64-unknown-linux-gnu"
    );
    assert_eq!(
        detect_target_from("linux", "aarch64").unwrap(),
        "aarch64-unknown-linux-gnu"
    );
    assert!(detect_target_from("macos", "x86_64").is_err());
    assert!(detect_target_from("windows", "x86_64").is_err());

    assert_eq!(
        infer_default_prefix(Some(Path::new("/opt/homebrew/bin/foreman"))),
        PathBuf::from("/opt/homebrew")
    );
    assert_eq!(
        infer_default_prefix(Some(Path::new("/Users/dev/target/debug/foreman"))),
        PathBuf::from("/usr/local")
    );
    assert_eq!(
        infer_default_prefix(Some(Path::new("/bin/foreman"))),
        PathBuf::from("/usr/local")
    );
}

#[test]
fn sha256_tarball_modes_and_post_extraction_tree_validators_fail_closed() {
    let tmp = TempDir::new().unwrap();
    let data = b"hello foreman release";
    let digest = sha256_hex(data);
    let tar = tmp
        .path()
        .join("foreman-0.266.6-aarch64-apple-darwin.tar.gz");
    let sha = tmp
        .path()
        .join("foreman-0.266.6-aarch64-apple-darwin.tar.gz.sha256");
    fs::write(&tar, data).unwrap();
    fs::write(
        &sha,
        format!("{digest}  foreman-0.266.6-aarch64-apple-darwin.tar.gz\n"),
    )
    .unwrap();
    assert_eq!(
        verify_file_sha256(&tar, &sha, "foreman-0.266.6-aarch64-apple-darwin.tar.gz").unwrap(),
        digest
    );

    for bad_line in [
        format!(
            "{}  foreman-0.266.6-aarch64-apple-darwin.tar.gz\n",
            "0".repeat(64)
        ),
        format!("{digest}  other.tar.gz\n"),
        format!(
            "{}  foreman-0.266.6-aarch64-apple-darwin.tar.gz\n",
            digest.to_uppercase()
        ),
        format!("{digest} foreman-0.266.6-aarch64-apple-darwin.tar.gz\n"),
        format!("{digest}  foreman-0.266.6-aarch64-apple-darwin.tar.gz\nextra\n"),
        String::new(),
    ] {
        fs::write(&sha, &bad_line).unwrap();
        assert!(
            verify_file_sha256(&tar, &sha, "foreman-0.266.6-aarch64-apple-darwin.tar.gz").is_err(),
            "should reject {bad_line:?}"
        );
    }

    let link = tmp.path().join("link.tar.gz");
    symlink(&tar, &link).unwrap();
    fs::write(&sha, format!("{digest}  link.tar.gz\n")).unwrap();
    assert!(verify_file_sha256(&link, &sha, "link.tar.gz").is_err());

    let good_plain = vec![
        "foreman-0.266.6-aarch64-apple-darwin/".to_owned(),
        "foreman-0.266.6-aarch64-apple-darwin/bin/foreman".to_owned(),
    ];
    let good_verbose = vec![
        "drwxr-xr-x 0 root wheel 0 Dec 13 00:00 foreman-0.266.6-aarch64-apple-darwin/".to_owned(),
        "-rwxr-xr-x 0 root wheel 10 Dec 13 00:00 foreman-0.266.6-aarch64-apple-darwin/bin/foreman"
            .to_owned(),
    ];
    assert!(
        validate_tar_verbose_entries(
            &good_plain,
            &good_verbose,
            "foreman-0.266.6-aarch64-apple-darwin"
        )
        .is_ok()
    );

    assert!(
        validate_tar_verbose_entries(
            &good_plain,
            &good_verbose[..1],
            "foreman-0.266.6-aarch64-apple-darwin"
        )
        .is_err()
    );

    for bad_mode in [
        "lrwxr-xr-x",
        "hrwxr-xr-x",
        "crw-r--r--",
        "brw-r--r--",
        "prw-r--r--",
        "srwxr-xr-x",
        "-rwsr-xr-x",
        "-rwSr-xr-x",
        "-rwxr-sr-x",
        "drwxr-xr-t",
        "drwxr-xr-T",
        "-rwxr-xr-x@",
    ] {
        let bad_verbose = vec![
            "drwxr-xr-x 0 root wheel 0 Dec 13 00:00 foreman-0.266.6-aarch64-apple-darwin/"
                .to_owned(),
            format!(
                "{bad_mode} 0 root wheel 10 Dec 13 00:00 foreman-0.266.6-aarch64-apple-darwin/bin/foreman"
            ),
        ];
        assert!(
            validate_tar_verbose_entries(
                &good_plain,
                &bad_verbose,
                "foreman-0.266.6-aarch64-apple-darwin"
            )
            .is_err(),
            "should reject mode {bad_mode}"
        );
    }

    for bad_entries in [
        vec![],
        vec!["".to_owned()],
        vec!["/etc/passwd".to_owned()],
        vec!["foreman-0.266.6-aarch64-apple-darwin/../evil".to_owned()],
        vec!["other-dir/bin/foreman".to_owned()],
        vec!["foreman-0.266.6-aarch64-apple-darwin/bin//foreman".to_owned()],
        vec!["foreman-0.266.6-aarch64-apple-darwin/./bin/foreman".to_owned()],
        vec!["foreman-0.266.6-aarch64-apple-darwin\\bin\\foreman".to_owned()],
    ] {
        assert!(
            validate_tar_entries(&bad_entries, "foreman-0.266.6-aarch64-apple-darwin").is_err(),
            "should reject {bad_entries:?}"
        );
    }

    let hard_dir = tmp.path().join("hardlink-tree");
    fs::create_dir_all(&hard_dir).unwrap();
    let f1 = hard_dir.join("a");
    let f2 = hard_dir.join("b");
    fs::write(&f1, "x").unwrap();
    fs::hard_link(&f1, &f2).unwrap();
    assert!(validate_trusted_tree(&hard_dir).is_err());

    let sym_bundle = tmp.path().join("sym-bundle");
    let ext_bin = tmp.path().join("ext-bin");
    fs::create_dir_all(&sym_bundle).unwrap();
    fs::create_dir_all(&ext_bin).unwrap();
    for bin in NATIVE_BINARIES {
        fs::write(ext_bin.join(bin), "bin").unwrap();
    }
    symlink(&ext_bin, sym_bundle.join("bin")).unwrap();
    fs::create_dir_all(sym_bundle.join("share/foreman")).unwrap();
    assert!(verify_extracted_native_bundle(&sym_bundle).is_err());
}

#[test]
fn distribution_extraction_reuses_valid_refuses_symlink_and_replaces_incomplete_or_forced() {
    let tmp = TempDir::new().unwrap();
    let ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    let releases = tmp.path().join("releases");
    let archive = tmp.path().join("foreman-distribution-0.266.6.tar.gz");
    fs::write(&archive, b"archive").unwrap();

    let (dist_root, status) =
        extract_distribution_to_releases(&ops, &archive, &releases, "0.266.6", false).unwrap();
    assert_eq!(status, "ok");
    assert!(dist_root.join("install.mjs").is_file());

    let (_, status2) =
        extract_distribution_to_releases(&ops, &archive, &releases, "0.266.6", false).unwrap();
    assert_eq!(status2, "reused");

    let (_, status3) =
        extract_distribution_to_releases(&ops, &archive, &releases, "0.266.6", true).unwrap();
    assert_eq!(status3, "ok");

    fs::remove_file(dist_root.join("release.json")).unwrap();
    let (_, status4) =
        extract_distribution_to_releases(&ops, &archive, &releases, "0.266.6", false).unwrap();
    assert_eq!(status4, "ok");
    assert!(dist_root.join("release.json").is_file());

    fs::remove_dir_all(&dist_root).unwrap();
    let decoy = tmp.path().join("decoy");
    fs::create_dir_all(&decoy).unwrap();
    symlink(&decoy, &dist_root).unwrap();
    assert!(extract_distribution_to_releases(&ops, &archive, &releases, "0.266.6", false).is_err());
    assert!(extract_distribution_to_releases(&ops, &archive, &releases, "0.266.6", true).is_err());
}

#[test]
fn incomplete_release_lists_missing_native_assets_before_download() {
    let tmp = TempDir::new().unwrap();
    let env = make_env(&tmp, Platform::MacOs);
    let ops = FakeOps::new_happy("0.276.11", "aarch64-apple-darwin");
    ops.download_files
        .borrow_mut()
        .retain(|name, _| name.starts_with("foreman-distribution-"));
    *ops.release_result.borrow_mut() = Ok(serde_json::from_value(json!({
        "tagName": "v0.276.11",
        "isDraft": false,
        "assets": [
            {"name": "foreman-distribution-0.276.11.tar.gz"},
            {"name": "foreman-distribution-0.276.11.tar.gz.sha256"},
            {"name": "release.json"}
        ]
    }))
    .unwrap());

    let err = execute_upgrade(test_rpc(true), default_args(), &env, &ops).unwrap_err();
    let CliError::Runtime { message, .. } = err else {
        panic!("{err:?}");
    };
    assert!(
        !ops.calls.borrow().iter().any(|c| c == "download"),
        "{message}"
    );
    let native = "foreman-0.276.11-aarch64-apple-darwin.tar.gz";
    assert!(message.contains("v0.276.11"), "{message}");
    assert!(
        message.contains(&format!("{native}, {native}.sha256")),
        "{message}"
    );
}

#[test]
fn incomplete_release_rejects_unfinished_or_empty_assets_before_download() {
    let tmp = TempDir::new().unwrap();
    let env = make_env(&tmp, Platform::MacOs);
    let archive = "foreman-distribution-0.276.11.tar.gz";
    for (state, size) in [("starter", 0), ("starter", 1), ("uploaded", 0)] {
        let ops = FakeOps::new_happy("0.276.11", "aarch64-apple-darwin");
        let assets: Vec<_> = ops
            .download_files
            .borrow()
            .keys()
            .map(|name| {
                if name == archive {
                    json!({"name": name, "state": state, "size": size})
                } else {
                    json!({"name": name, "state": "uploaded", "size": 1})
                }
            })
            .collect();
        *ops.release_result.borrow_mut() = Ok(serde_json::from_value(json!({
            "tagName": "v0.276.11", "isDraft": false, "assets": assets
        }))
        .unwrap());

        let result = execute_upgrade(test_rpc(true), default_args(), &env, &ops);
        assert!(
            !ops.calls.borrow().iter().any(|c| c == "download"),
            "downloaded {archive} with state={state}, size={size}"
        );
        let CliError::Runtime { message, .. } = result.unwrap_err() else {
            panic!("expected release asset error");
        };
        assert!(message.contains(archive), "{message}");
    }
}

#[test]
fn incomplete_download_reports_missing_staged_asset_before_checksum_verification() {
    let tmp = TempDir::new().unwrap();
    let env = make_env(&tmp, Platform::MacOs);
    let ops = FakeOps::new_happy("0.276.11", "aarch64-apple-darwin");
    let omitted = "foreman-0.276.11-aarch64-apple-darwin.tar.gz.sha256";
    ops.download_files.borrow_mut().remove(omitted);

    let err = execute_upgrade(test_rpc(true), default_args(), &env, &ops).unwrap_err();
    let CliError::Runtime { message, .. } = err else {
        panic!("{err:?}");
    };
    assert!(ops.calls.borrow().iter().any(|c| c == "download"));
    assert!(message.contains(omitted), "{message}");
    assert!(message.contains("staging"), "{message}");
}

#[test]
fn checksum_mismatch_tar_traversal_and_bad_mode_abort_before_installing() {
    let tmp = TempDir::new().unwrap();
    let env = make_env(&tmp, Platform::MacOs);

    let ops = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    ops.download_files.borrow_mut().insert(
        "foreman-0.266.6-aarch64-apple-darwin.tar.gz".to_owned(),
        b"tampered-bytes".to_vec(),
    );
    let mut args = default_args();
    args.prefix = Some(tmp.path().join("prefix-tampered"));
    args.releases_dir = Some(tmp.path().join("rel-tampered"));
    assert!(execute_upgrade(test_rpc(true), args, &env, &ops).is_err());
    assert!(!tmp.path().join("prefix-tampered/bin/foreman").exists());

    let ops2 = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    ops2.tar_listings.borrow_mut().insert(
        "foreman-distribution-0.266.6.tar.gz".to_owned(),
        vec!["foreman-distribution-0.266.6/../../escape".to_owned()],
    );
    ops2.tar_verbose.borrow_mut().insert(
        "foreman-distribution-0.266.6.tar.gz".to_owned(),
        vec![
            "-rw-r--r-- 0 root wheel 1 Dec 13 00:00 foreman-distribution-0.266.6/../../escape"
                .to_owned(),
        ],
    );
    let mut args2 = default_args();
    args2.prefix = Some(tmp.path().join("prefix-escape"));
    args2.releases_dir = Some(tmp.path().join("rel-escape"));
    assert!(execute_upgrade(test_rpc(true), args2, &env, &ops2).is_err());
    assert!(!tmp.path().join("prefix-escape/bin/foreman").exists());

    let ops3 = FakeOps::new_happy("0.266.6", "aarch64-apple-darwin");
    ops3.tar_verbose.borrow_mut().insert(
        "foreman-distribution-0.266.6.tar.gz".to_owned(),
        vec![
            "drwxr-xr-x 0 root wheel 0 Dec 13 00:00 foreman-distribution-0.266.6/".to_owned(),
            "lrwxr-xr-x 0 root wheel 0 Dec 13 00:00 foreman-distribution-0.266.6/install.mjs -> /etc/passwd".to_owned(),
            "-rw-r--r-- 0 root wheel 50 Dec 13 00:00 foreman-distribution-0.266.6/release.json".to_owned(),
        ],
    );
    let mut args3 = default_args();
    args3.prefix = Some(tmp.path().join("prefix-symlink"));
    args3.releases_dir = Some(tmp.path().join("rel-symlink"));
    assert!(execute_upgrade(test_rpc(true), args3, &env, &ops3).is_err());
    assert!(!tmp.path().join("prefix-symlink/bin/foreman").exists());
}
