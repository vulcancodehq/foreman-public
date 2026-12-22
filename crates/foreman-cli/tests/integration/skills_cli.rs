use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;

use serde_json::Value;

fn skills(root: &Path, args: &[&str], exit: i32) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_foreman"))
        .env("HOME", root.join("home"))
        .env("XDG_STATE_HOME", root.join("state"))
        .arg("skills")
        .args(args)
        .arg("--source")
        .arg(root.join("share/foreman/skills"))
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(exit), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn private_tmp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn fixture(root: &Path, name: &str) -> std::path::PathBuf {
    let dir = root.join("share/foreman/skills").join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), "---\nname: test\n---\nshared\n").unwrap();
    dir
}

#[test]
fn preview_install_migration_status_and_stale_refresh_are_host_specific() {
    let tmp = private_tmp();
    let root = tmp.path();
    let dir = fixture(root, "foreman");
    let blocks = "<!-- host:claude -->\nC\n<!-- /host -->\n<!-- host:codex -->\nX\n<!-- /host -->\n<!-- host:agy -->\nA\n<!-- /host -->\n";
    fs::write(
        dir.join("SKILL.md"),
        format!("---\ndisable-model-invocation: false\nname: test\n---\n{blocks}"),
    )
    .unwrap();
    fs::create_dir(dir.join("agents")).unwrap();
    fs::write(
        dir.join("agents/openai.yaml"),
        "interface: {display_name: Demo}\npolicy: {allow_implicit_invocation: true, extra: 2}\n",
    )
    .unwrap();
    fs::write(dir.join("claude-settings.json"), "{}").unwrap();
    for file in ["doc.mdx", "ref.markdown"] {
        fs::write(dir.join(file), blocks).unwrap();
    }
    let preview = skills(root, &["install", "--dry-run"], 0);
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["skills"].as_array().unwrap().len(), 3);
    assert_eq!(
        skills(root, &["status"], 1)["skills"][0]["status"],
        "pending"
    );
    assert!(!root.join("home").exists() && !root.join("state").exists());
    let legacy = root.join("home/.agents/skills/foreman");
    fs::DirBuilder::new()
        .mode(0o755)
        .recursive(true)
        .create(legacy.parent().unwrap())
        .unwrap();
    symlink(&dir, &legacy).unwrap();
    let install = skills(root, &["install"], 0);
    assert_eq!(install["dry_run"], false);
    for (i, (host, rel, content)) in [
        ("claude", ".claude/skills", "C\n"),
        ("codex", ".agents/skills", "X\n"),
        ("agy", ".gemini/config/skills", "A\n"),
    ]
    .into_iter()
    .enumerate()
    {
        let link = root.join("home").join(rel).join("foreman");
        assert_eq!(install["skills"][i]["status"], "applied");
        assert_eq!(
            fs::read_link(&link).unwrap(),
            root.join("state/foreman/rendered-skills")
                .join(host)
                .join("foreman")
        );
        for file in ["doc.mdx", "ref.markdown"] {
            assert_eq!(fs::read_to_string(link.join(file)).unwrap(), content);
        }
        let md = fs::read_to_string(link.join("SKILL.md")).unwrap();
        assert!(md.ends_with(&format!("---\n{content}")));
        if host == "claude" {
            assert_eq!(
                md,
                "---\nname: test\ndisable-model-invocation: true\n---\nC\n"
            );
        }
        assert_eq!(link.join("claude-settings.json").exists(), host == "claude");
        assert_eq!(link.join("agents").exists(), host == "codex");
    }
    let yaml: Value =
        serde_yaml_ng::from_slice(&fs::read(legacy.join("agents/openai.yaml")).unwrap()).unwrap();
    assert_eq!(yaml["interface"]["display_name"], "Demo");
    assert_eq!(yaml["policy"]["extra"], 2);
    assert_eq!(yaml["policy"]["allow_implicit_invocation"], false);
    let ino = fs::metadata(&legacy).unwrap().ino();
    assert_eq!(skills(root, &["status"], 0)["skills"][0]["status"], "done");
    assert_eq!(skills(root, &["install"], 0)["skills"][1]["status"], "done");
    assert_eq!(fs::metadata(&legacy).unwrap().ino(), ino);
    fs::remove_file(dir.join("doc.mdx")).unwrap();
    assert_eq!(
        skills(root, &["status", "--host", "codex"], 1)["skills"][0]["status"],
        "pending"
    );
    assert!(legacy.join("doc.mdx").exists());
    let cache = fs::read_link(&legacy).unwrap();
    let previous = cache.join("previous");
    fs::create_dir(&previous).unwrap();
    fs::copy(cache.join("SKILL.md"), previous.join("SKILL.md")).unwrap();
    fs::remove_file(&legacy).unwrap();
    symlink(&previous, &legacy).unwrap();
    let refresh = skills(root, &["install", "--host", "codex", "--host", "agy"], 0);
    assert_eq!(refresh["skills"].as_array().unwrap().len(), 2);
    assert_eq!(fs::read_link(&legacy).unwrap(), cache);
    assert!(legacy.join("SKILL.md").is_file());
    assert!(!previous.exists());
    assert_ne!(fs::metadata(&legacy).unwrap().ino(), ino);
    assert!(!legacy.join("doc.mdx").exists());
    assert!(root.join("home/.claude/skills/foreman/doc.mdx").exists());
}

#[test]
fn installed_coordinator_omits_the_enforcer_inventory() -> std::io::Result<()> {
    let tmp = private_tmp();
    let root = tmp.path();
    let source = fixture(root, "foreman-coordinator");
    let references = source.join("references");
    fs::create_dir(&references)?;
    fs::write(references.join("enforcers.md"), "inventory\n")?;
    fs::write(references.join("launch-and-refine.md"), "workflow\n")?;

    let report = skills(root, &["install"], 0);
    for (index, host) in [".claude/skills", ".agents/skills", ".gemini/config/skills"]
        .into_iter()
        .enumerate()
    {
        assert_eq!(report["skills"][index]["status"], "applied");
        let link = root.join("home").join(host).join("foreman-coordinator");
        assert!(link.join("references/launch-and-refine.md").is_file());
        assert!(!link.join("references/enforcers.md").try_exists()?);
    }
    assert!(references.join("enforcers.md").is_file());
    Ok(())
}

#[test]
fn operator_paths_and_untrusted_cache_or_host_ancestors_are_never_replaced() {
    for (rel, kind) in [
        ("home/.agents/skills/foreman", "file"),
        ("home/.agents/skills/foreman", "directory"),
        ("home/.agents/skills/foreman", "foreign"),
        ("home/.agents/skills/foreman", "dangling"),
        ("home/.agents/skills", "foreign"),
        ("state/foreman/rendered-skills", "foreign"),
        ("state/foreman/rendered-skills/codex/foreman", "directory"),
        ("state/foreman/rendered-skills/codex/foreman", "foreign"),
    ] {
        let tmp = private_tmp();
        let root = tmp.path();
        fixture(root, "foreman");
        let path = root.join(rel);
        fs::DirBuilder::new()
            .mode(0o755)
            .recursive(true)
            .create(path.parent().unwrap())
            .unwrap();
        let other = root.join("other");
        fs::create_dir(&other).unwrap();
        match kind {
            "file" => fs::write(&path, "keep").unwrap(),
            "directory" => fs::create_dir(&path).unwrap(),
            "foreign" => symlink(&other, &path).unwrap(),
            _ => symlink(root.join("missing"), &path).unwrap(),
        }
        let inode = fs::symlink_metadata(&path).unwrap().ino();
        for args in [
            &["install", "--host", "codex"],
            &["status", "--host", "codex"],
        ] {
            let r = skills(root, args, 1);
            assert_eq!(r["skills"][0]["status"], "refused");
            assert!(
                r["skills"][0]["fix"]
                    .as_str()
                    .unwrap()
                    .contains(path.to_str().unwrap())
            );
        }
        assert_eq!(fs::symlink_metadata(path).unwrap().ino(), inode);
        assert!(fs::read_dir(other).unwrap().next().is_none());
    }
}

#[test]
fn invalid_source_aborts_before_any_publication() {
    let tmp = private_tmp();
    let root = tmp.path();
    fixture(root, "first");
    let dir = fixture(root, "second");
    let file = dir.join(".md");
    for invalid in [
        "<!-- host:other -->",
        "<!-- host:agy -->",
        "<!-- /host -->",
        "<!-- host:codex -->\n<!-- host:agy -->\n<!-- /host -->\n<!-- /host -->",
    ] {
        fs::write(&file, invalid).unwrap();
        skills(root, &["install"], 2);
    }
    fs::remove_file(&file).unwrap();
    symlink(dir.join("SKILL.md"), &file).unwrap();
    skills(root, &["install"], 2);
    fs::remove_file(file).unwrap();
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let hidden = dir.join(std::ffi::OsStr::from_bytes(&[0xff]));
        symlink(dir.join("SKILL.md"), &hidden).unwrap();
        skills(root, &["install"], 2);
        fs::remove_file(hidden).unwrap();
    }
    fs::remove_file(dir.join("SKILL.md")).unwrap();
    skills(root, &["install"], 2);
    fs::remove_dir(&dir).unwrap();
    symlink(dir.parent().unwrap().join("first"), dir.clone()).unwrap();
    skills(root, &["install"], 2);
    assert!(!root.join("home").exists() && !root.join("state").exists());
}
