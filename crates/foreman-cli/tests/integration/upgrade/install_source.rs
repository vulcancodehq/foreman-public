use std::io::Read;
use std::os::unix::fs::symlink;

use super::*;

#[test]
fn a_staged_directory_remains_pinned_when_its_name_is_replaced() {
    let tmp = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let bundle = tmp.path().join("bundle");
    let bin = bundle.join("bin");
    let other = tmp.path().join("other");
    for path in [&bundle, &bin, &other] {
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
    }
    for (path, data) in [
        (bin.join("foreman"), "expected"),
        (other.join("foreman"), "substitute"),
    ] {
        fs::write(&path, data).unwrap();
        fs::set_permissions(path, Permissions::from_mode(0o600)).unwrap();
    }
    let source = SourceDir::open(&bundle).unwrap();
    let pinned = source.directory(OsStr::new("bin")).unwrap();
    fs::rename(&bin, bundle.join("previous-bin")).unwrap();
    symlink(other, bin).unwrap();

    assert!(source.directory(OsStr::new("bin")).is_err());
    let mut contents = String::new();
    pinned
        .file(OsStr::new("foreman"))
        .unwrap()
        .read_to_string(&mut contents)
        .unwrap();
    assert_eq!(contents, "expected");
}
