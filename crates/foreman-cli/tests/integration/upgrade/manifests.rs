use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

use super::*;

fn xml(body: &str) -> String {
    format!("<plist version=\"1.0\"><dict>{body}</dict></plist>")
}

#[test]
fn sidecar_comparison_uses_parsed_values_and_the_previous_template() {
    let old_xml = xml("<key>A</key><false/><key>B</key><string>keep</string>");
    let new_xml = xml("<key>A</key><true/><key>B</key><string>keep</string>");
    let reordered = xml("\n <key>B</key>\n<string>keep</string>\n <key>A</key> <true/>");
    let edited = xml("<key>A</key><true/><key>B</key><string>local</string>");
    let old = parse_plist(old_xml.as_bytes()).unwrap();
    let new = parse_plist(new_xml.as_bytes()).unwrap();
    let mut binary = Vec::new();
    Value::Dictionary(new.clone())
        .to_writer_binary(&mut binary)
        .unwrap();

    for (installed, previous, next, expected) in [
        (
            reordered.as_bytes(),
            vec![old.clone()],
            Some(&new),
            PlistDecision::Current,
        ),
        (
            binary.as_slice(),
            vec![],
            Some(&new),
            PlistDecision::Current,
        ),
        (
            old_xml.as_bytes(),
            vec![new.clone(), old.clone()],
            Some(&new),
            PlistDecision::Replace,
        ),
        (
            old_xml.as_bytes(),
            vec![],
            Some(&new),
            PlistDecision::Differs,
        ),
        (
            edited.as_bytes(),
            vec![old.clone()],
            Some(&new),
            PlistDecision::Differs,
        ),
        (
            b"unparseable",
            vec![old.clone()],
            Some(&new),
            PlistDecision::Differs,
        ),
        (
            old_xml.as_bytes(),
            vec![old.clone()],
            None,
            PlistDecision::Missing,
        ),
    ] {
        assert_eq!(decide(installed, &previous, next), expected);
    }
}

#[test]
fn template_rendering_changes_only_the_executable_at_a_custom_prefix() {
    let original = xml(concat!(
        "<key>ProgramArguments</key><array><string>/usr/local/bin/foreman-reviewerd</string>",
        "<string>/usr/local/bin/unchanged</string></array>",
        "<key>EnvironmentVariables</key><dict><key>PATH</key><string>/usr/local/bin:/opt/homebrew/bin</string></dict>",
    ));
    let tmp = tempfile::tempdir().unwrap();
    let launchd = tmp.path().join(BUNDLED_LAUNCHD);
    fs::create_dir_all(&launchd).unwrap();
    fs::write(launchd.join("template.plist"), &original).unwrap();
    let assets = SharedAssets::open(tmp.path()).unwrap();
    for prefix in [Path::new("/usr/local"), Path::new("/opt/homebrew")] {
        let template = Template::read(&assets, "template", prefix)
            .unwrap()
            .unwrap();
        let rendered = template.render(prefix).unwrap();
        let expected = original.replace(
            "/usr/local/bin/foreman-reviewerd",
            &format!("{}/bin/foreman-reviewerd", prefix.display()),
        );
        assert_eq!(
            parse_plist(&rendered).unwrap(),
            parse_plist(expected.as_bytes()).unwrap()
        );
        if prefix == Path::new("/usr/local") {
            assert_eq!(rendered.as_ref(), original.as_bytes());
        }
    }
}

#[test]
fn manual_update_at_default_prefix_uses_the_template_without_a_path_edit() {
    let dest = PathBuf::from("/Library/LaunchDaemons/com.vulcancodehq.foreman.brokerd.plist");
    let service = ServiceTarget {
        step_name: "service-brokerd".to_owned(),
        label: "com.vulcancodehq.foreman.brokerd".to_owned(),
        manifest_path: dest,
        installed: true,
        use_sudo: true,
        program: "launchctl",
        args: Vec::new(),
    };
    assert_eq!(
        manual_update(Path::new(DEFAULT_PREFIX), &service)
            .lines()
            .skip(1)
            .map(|line| line.split_whitespace().nth(1).unwrap())
            .collect::<Vec<_>>(),
        ["install", "launchctl", "launchctl"]
    );
}

#[test]
fn refresh_only_replaces_an_existing_regular_installation() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("new-helper");
    let installed = tmp.path().join("helper");
    let owner = foreman_ipc::current_euid();
    fs::write(&source, b"new").unwrap();
    assert!(!replace_installed(&source, &installed, 0o755, owner).unwrap());
    assert!(!installed.exists());

    symlink(&source, &installed).unwrap();
    assert!(replace_installed(&source, &installed, 0o755, owner).is_err());
    fs::remove_file(&installed).unwrap();
    fs::write(&installed, b"old").unwrap();
    fs::set_permissions(&installed, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(replace_installed(&source, &installed, 0o755, owner).unwrap());
    assert_eq!(fs::read(&installed).unwrap(), b"new");
    let meta = fs::metadata(&installed).unwrap();
    assert_eq!(meta.uid(), owner);
    assert_eq!(meta.mode() & 0o777, 0o755);
}
