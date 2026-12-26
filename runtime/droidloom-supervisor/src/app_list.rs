//! Android's list of installed apps, whose loss used to cost every app its data.
//!
//! The framework (`DroidloomAppKeeper` in `android/framework/0016`) ends the
//! boot when no copy of the list can be read and leaves [`LOST`] for the host.
//! Apps a readable list does not name are moved below [`SET_ASIDE`].
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::android_files;

const LOST: &str = "data/system/droidloom-app-list-lost";
const SET_ASIDE: &str = "data/droidloom-set-aside";

/// Forget what an earlier start reported: this one reads the list again.
pub(super) fn clear(data_dir: &Path) -> io::Result<()> {
    let report = data_dir.join(LOST);
    if !report.parent().is_some_and(android_files::is_real_folder) {
        return Ok(());
    }
    match fs::remove_file(report) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Why Android stopped its boot, when its list of apps is lost.
pub(super) fn lost(data_dir: &Path) -> Option<String> {
    // Android writes below data_dir: only a plain file counts, and none of
    // its text is shown.
    fs::symlink_metadata(data_dir.join(LOST))
        .is_ok_and(|metadata| metadata.file_type().is_file())
        .then(|| {
            "Android's list of installed apps is damaged. Droidloom stopped before any app or its data was changed.\nTo put a backup back: sudo droidloomctl restore FILE. To let Android read the list again: sudo systemctl restart droidloomd, then droidloomctl start.".into()
        })
}

/// The folder with apps and data Android did not recognize, when there is one.
pub(super) fn set_aside(data_dir: &Path) -> Option<PathBuf> {
    let folder = data_dir.join(SET_ASIDE);
    fs::symlink_metadata(&folder)
        .is_ok_and(|metadata| metadata.is_dir())
        .then_some(folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_list_is_reported_until_the_next_start() {
        let data = tempfile::tempdir().unwrap();
        assert!(lost(data.path()).is_none());
        clear(data.path()).unwrap();
        fs::create_dir_all(data.path().join("data/system")).unwrap();
        fs::write(data.path().join(LOST), "text from Android").unwrap();
        let reason = lost(data.path()).unwrap();
        assert!(!reason.contains("text from Android"));
        clear(data.path()).unwrap();
        assert!(lost(data.path()).is_none());
    }

    #[test]
    fn only_a_plain_file_and_a_real_folder_count() {
        let data = tempfile::tempdir().unwrap();
        fs::create_dir_all(data.path().join("data/system")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", data.path().join(LOST)).unwrap();
        assert!(lost(data.path()).is_none());
        std::os::unix::fs::symlink("/etc", data.path().join(SET_ASIDE)).unwrap();
        assert!(set_aside(data.path()).is_none());
        fs::remove_file(data.path().join(SET_ASIDE)).unwrap();
        fs::create_dir(data.path().join(SET_ASIDE)).unwrap();
        assert_eq!(set_aside(data.path()), Some(data.path().join(SET_ASIDE)));

        // A folder that is a link leads to no file of Android's.
        let elsewhere = tempfile::tempdir().unwrap();
        let other = elsewhere.path().join("droidloom-app-list-lost");
        fs::write(&other, "not Android's").unwrap();
        fs::remove_dir_all(data.path().join("data/system")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), data.path().join("data/system")).unwrap();
        clear(data.path()).unwrap();
        assert!(other.exists());
    }
}
