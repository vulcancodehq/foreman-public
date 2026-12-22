use std::collections::HashMap;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

pub(super) struct SeedCache {
    pub(super) root: PathBuf,
    operator_uid: u32,
    validated: Mutex<HashMap<String, SeedFingerprint>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SeedFingerprint {
    dev: u64,
    ino: u64,
    ctime: (i64, i64),
    mtime: (i64, i64),
}

impl SeedFingerprint {
    fn new(meta: &Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            ctime: (meta.ctime(), meta.ctime_nsec()),
            mtime: (meta.mtime(), meta.mtime_nsec()),
        }
    }
}

impl SeedCache {
    pub(super) fn new(root: PathBuf) -> Self {
        Self {
            root,
            operator_uid: 0,
            validated: Mutex::default(),
        }
    }

    pub(super) fn resolve(&self, hash: &str) -> Option<PathBuf> {
        self.resolve_with(hash, inspect_seed)
    }

    fn resolve_with(
        &self,
        hash: &str,
        inspect: impl FnOnce(&Path, u32, bool) -> io::Result<Option<SeedFingerprint>>,
    ) -> Option<PathBuf> {
        let candidate = self.candidate(hash)?;
        {
            let mut validated = self.validated.lock().unwrap_or_else(|p| p.into_inner());
            if candidate
                .fingerprint
                .is_some_and(|fingerprint| validated.get(hash) == Some(&fingerprint))
            {
                return Some(candidate.path);
            }
            validated.remove(hash);
        }

        let canonical = fs::canonicalize(&candidate.path).ok()?;
        match inspect(
            &canonical,
            self.operator_uid,
            candidate.fingerprint.is_some(),
        ) {
            Ok(inspected) => {
                if let Some(fingerprint) = inspected
                    && candidate.fingerprint == Some(fingerprint)
                {
                    self.validated
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(hash.to_owned(), fingerprint);
                }
                Some(candidate.path)
            }
            Err(error) => {
                tracing::warn!(seed = %candidate.path.display(), %error, "refusing unconfined seed");
                None
            }
        }
    }

    fn candidate(&self, hash: &str) -> Option<SeedSource> {
        let root_meta = self.trusted_root(hash)?;
        let entry = self.root.join(hash);
        let entry_meta = fs::symlink_metadata(&entry).ok()?;
        if !trusted_dir(&entry_meta) || (entry_meta.mode() & 0o222 != 0 && entry_meta.uid() != 0) {
            tracing::warn!(seed = %entry.display(), "refusing writable or untrusted seed entry");
            return None;
        }

        let operator_entry = entry_meta.uid() == self.operator_uid;
        let nested = entry.join("node_modules");
        let (candidate, meta) = match fs::symlink_metadata(&nested) {
            Ok(meta) if trusted_dir(&meta) => (nested, meta),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (entry, entry_meta),
            _ => return None,
        };
        let cacheable = operator_entry
            && root_meta.uid() == self.operator_uid
            && meta.uid() == self.operator_uid
            && meta.mode() & 0o222 == 0;
        Some(SeedSource {
            path: candidate,
            fingerprint: cacheable.then(|| SeedFingerprint::new(&meta)),
        })
    }

    fn trusted_root(&self, hash: &str) -> Option<Metadata> {
        if !foreman_protocol::is_sha256_hex(hash) {
            return None;
        }
        let root_meta = fs::symlink_metadata(&self.root).ok()?;
        if !trusted_dir(&root_meta) {
            tracing::warn!(seed_root = %self.root.display(), "refusing untrusted seed_cache_root");
            return None;
        }
        Some(root_meta)
    }
}

struct SeedSource {
    path: PathBuf,
    fingerprint: Option<SeedFingerprint>,
}

fn trusted_dir(meta: &Metadata) -> bool {
    meta.is_dir() && meta.mode() & 0o022 == 0
}

fn inspect_seed(
    root: &Path,
    operator_uid: u32,
    mut immutable: bool,
) -> io::Result<Option<SeedFingerprint>> {
    let root_meta = fs::symlink_metadata(root)?;
    let fingerprint = SeedFingerprint::new(&root_meta);
    immutable &=
        root_meta.is_dir() && root_meta.uid() == operator_uid && root_meta.mode() & 0o222 == 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let meta = fs::symlink_metadata(&path)?;
            immutable &= meta.uid() == operator_uid && meta.dev() == fingerprint.dev;
            if meta.is_symlink() {
                if !fs::canonicalize(&path)?.starts_with(root) {
                    return Err(io::Error::other("seed symlink escapes its root"));
                }
                immutable = immutable && link_resolves_inside_seed(root, &path);
            } else {
                immutable &= meta.mode() & 0o222 == 0;
                if meta.is_dir() {
                    stack.push(path);
                }
            }
        }
    }
    Ok(immutable.then_some(fingerprint))
}

fn link_resolves_inside_seed(root: &Path, link: &Path) -> bool {
    let Some(parent) = link.parent() else {
        return false;
    };
    let Ok(target) = fs::read_link(link) else {
        return false;
    };
    let mut resolved = parent.to_path_buf();
    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => {
                resolved.push(name);
                if !fs::symlink_metadata(&resolved).is_ok_and(|meta| !meta.is_symlink()) {
                    return false;
                }
            }
            Component::ParentDir if resolved != root => {
                resolved.pop();
            }
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn test_cache(root: &Path) -> SeedCache {
        set_mode(root, 0o755);
        let mut cache = SeedCache::new(root.to_path_buf());
        cache.operator_uid = fs::symlink_metadata(root).unwrap().uid();
        cache
    }

    #[test]
    fn immutable_seed_is_inspected_once_and_replacement_invalidates_it() {
        let dir = tempfile::tempdir().unwrap();
        let cache = test_cache(dir.path());
        let hash = "a".repeat(64);
        let seed = dir.path().join(&hash);
        fs::create_dir(&seed).unwrap();
        fs::write(seed.join("package"), "immutable content").unwrap();
        set_mode(&seed.join("package"), 0o444);
        symlink("package", seed.join("link")).unwrap();
        set_mode(&seed, 0o555);
        let inspections = Cell::new(0);
        let inspect = |path: &Path, uid, immutable| {
            inspections.update(|count| count + 1);
            inspect_seed(path, uid, immutable)
        };

        assert_eq!(
            cache.resolve_with(&hash, inspect).as_deref(),
            Some(seed.as_path())
        );
        assert_eq!(
            cache.resolve_with(&hash, inspect).as_deref(),
            Some(seed.as_path())
        );
        assert_eq!(inspections.get(), 1);

        let previous = dir.path().join("previous");
        set_mode(&seed, 0o755);
        fs::rename(&seed, &previous).unwrap();
        set_mode(&previous, 0o555);
        fs::write(dir.path().join("outside"), "outside the seed").unwrap();
        set_mode(&dir.path().join("outside"), 0o644);
        fs::create_dir(&seed).unwrap();
        symlink("../outside", seed.join("link")).unwrap();
        set_mode(&seed, 0o555);

        let replacement = cache.resolve_with(&hash, inspect);
        for path in [&previous, &seed] {
            set_mode(path, 0o755);
        }
        assert_eq!(replacement, None);
        assert_eq!(inspections.get(), 2);
    }

    #[test]
    fn mutable_seed_is_rechecked_for_escaping_and_dangling_links() {
        for (case, modules_mode, file_mode) in [
            ("mutable root", 0o755, 0o644),
            ("sealed root with a writable subdirectory", 0o555, 0o444),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let cache = test_cache(dir.path());
            let hash = "b".repeat(64);
            let entry = dir.path().join(&hash);
            let modules = entry.join("node_modules");
            let package = modules.join("mutable");
            fs::create_dir_all(&package).unwrap();
            fs::write(package.join("index.js"), "dependency").unwrap();
            set_mode(&package.join("index.js"), file_mode);
            fs::write(dir.path().join("outside"), "outside the seed").unwrap();
            set_mode(&dir.path().join("outside"), 0o644);
            set_mode(&package, 0o755);
            set_mode(&modules, modules_mode);
            set_mode(&entry, 0o555);
            let link = package.join("link");
            symlink("index.js", &link).unwrap();

            let inspections = Cell::new(0);
            let inspect = |path: &Path, uid, immutable| {
                inspections.update(|count| count + 1);
                inspect_seed(path, uid, immutable)
            };
            for expected_inspections in 1..=2 {
                assert_eq!(
                    cache.resolve_with(&hash, inspect).as_deref(),
                    Some(modules.as_path()),
                    "{case}",
                );
                assert_eq!(inspections.get(), expected_inspections, "{case}");
            }
            for (index, target) in ["../../../outside", "missing"].into_iter().enumerate() {
                fs::remove_file(&link).unwrap();
                symlink(target, &link).unwrap();
                assert!(
                    cache.resolve_with(&hash, inspect).is_none(),
                    "{case}: {target}"
                );
                assert_eq!(inspections.get(), index + 3, "{case}: {target}");
            }
            set_mode(&entry, 0o755);
            set_mode(&modules, 0o755);
        }
    }

    #[test]
    fn validation_of_a_different_seed_directory_cannot_populate_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = test_cache(dir.path());
        let hash = "c".repeat(64);
        let seed = dir.path().join(&hash);
        let other = dir.path().join("other");
        for path in [&seed, &other] {
            fs::create_dir(path).unwrap();
            set_mode(path, 0o555);
        }

        assert_eq!(
            cache.resolve_with(&hash, |_, uid, immutable| inspect_seed(
                &other, uid, immutable
            )),
            Some(seed.clone()),
        );
        let reinspected = Cell::new(false);
        let resolved = cache.resolve_with(&hash, |path, uid, immutable| {
            reinspected.set(true);
            inspect_seed(path, uid, immutable)
        });
        for path in [&seed, &other] {
            set_mode(path, 0o755);
        }
        assert_eq!(resolved, Some(seed));
        assert!(reinspected.get());
    }
}
