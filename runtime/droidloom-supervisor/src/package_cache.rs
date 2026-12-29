//! The APKs of SystemUI and of the contacts provider are overlaid inside an
//! immutable directory. Android's parser cache checks that directory's mtime,
//! so it cannot notice the replaced APK. Invalidate only these packages on
//! every boot, including rollback to stock.

use std::{fs, io, path::Path};

/// The folders of the overlaid apps.
const OVERLAID: [&str; 2] = ["SystemUI", "ContactsProvider"];

/// Whether Android made this cache entry from an overlaid app.
fn is_overlaid(name: &str) -> bool {
    OVERLAID.iter().any(|app| {
        name.strip_prefix(app)
            .is_some_and(|rest| rest.starts_with('-') || rest.starts_with(".apk-"))
    })
}

pub(crate) fn invalidate(root: &Path) -> io::Result<usize> {
    fn visit(path: &Path) -> io::Result<usize> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        };
        if !metadata.is_dir() {
            return Ok(0);
        }
        let mut removed = 0;
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                removed += visit(&entry.path())?;
            } else if kind.is_file() && entry.file_name().to_str().is_some_and(is_overlaid) {
                fs::remove_file(entry.path())?;
                removed += 1;
            }
        }
        Ok(removed)
    }
    if !crate::android_files::is_real_folder(&root.join("data/system")) {
        return Ok(0);
    }
    visit(&root.join("data/system/package_cache"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn drops_stale_manifests_of_overlaid_apps_without_touching_other_apps_or_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("data/system/package_cache/37");
        fs::create_dir_all(&cache).unwrap();
        for name in [
            "SystemUI-16-123",
            "SystemUI.apk-16-456",
            "ContactsProvider-16-321",
            "ContactsProvider.apk-16-654",
            "Settings-16-789",
        ] {
            fs::write(cache.join(name), "old parsed manifest").unwrap();
        }
        let external = tempfile::tempdir().unwrap();
        fs::write(external.path().join("SystemUI-16-123"), "outside cache").unwrap();
        symlink(external.path(), cache.join("linked-directory")).unwrap();
        symlink(
            external.path().join("SystemUI-16-123"),
            cache.join("SystemUI-linked"),
        )
        .unwrap();
        assert_eq!(invalidate(root.path()).unwrap(), 4);
        assert!(cache.join("Settings-16-789").exists());
        assert!(cache.join("SystemUI-linked").exists());
        assert!(external.path().join("SystemUI-16-123").exists());
        assert_eq!(invalidate(root.path()).unwrap(), 0);

        // Nor when Android's whole system folder is a link.
        let linked = tempfile::tempdir().unwrap();
        let elsewhere = root.path().join("data/system");
        fs::write(elsewhere.join("package_cache/SystemUI-16-1"), "outside").unwrap();
        fs::create_dir(linked.path().join("data")).unwrap();
        symlink(&elsewhere, linked.path().join("data/system")).unwrap();
        assert_eq!(invalidate(linked.path()).unwrap(), 0);
        assert!(elsewhere.join("package_cache/SystemUI-16-1").exists());
    }

    #[test]
    fn clean_data_image_needs_no_cache_directory() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(invalidate(root.path()).unwrap(), 0);
        assert!(!root.path().join("data").exists());
    }
}
