//! Files that Android's root can replace, read by the host's.
//!
//! A path leads where it would for Android: a link cannot leave its root. Only
//! plain files of a sensible size are read, so none can keep the reader waiting.
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

/// Larger than any list or property file of Android's.
const MAX_SIZE: u64 = 16 << 20;

/// The text of `path` below `root`.
pub(crate) fn read(root: &Path, path: &str) -> io::Result<String> {
    let root = File::open(root)?;
    let path = std::ffi::CString::new(path)?;
    // SAFETY: open_how is plain data; zero is its default.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK) as u64;
    how.resolve = libc::RESOLVE_IN_ROOT | libc::RESOLVE_NO_MAGICLINKS;
    // SAFETY: a live descriptor, a NUL-terminated path and `how`, which lives
    // for the call.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            path.as_ptr(),
            &raw const how,
            size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor returned by the kernel, owned from here on.
    let file = File::from(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) });
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_SIZE {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    let mut text = String::new();
    file.take(MAX_SIZE).read_to_string(&mut text)?;
    Ok(text)
}

/// Whether `path` is a folder itself and no link to one.
pub(crate) fn is_real_folder(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn links_stay_below_the_root() {
        let place = tempfile::tempdir().unwrap();
        let root = place.path().join("root");
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::write(place.path().join("outside"), "outside").unwrap();
        fs::write(root.join("etc/inside"), "inside").unwrap();
        symlink("/etc/inside", root.join("absolute")).unwrap();
        symlink("../../outside", root.join("etc/above")).unwrap();
        symlink(place.path().join("outside"), root.join("host")).unwrap();
        for path in ["etc/inside", "/etc/inside", "absolute"] {
            assert_eq!(read(&root, path).unwrap(), "inside", "{path}");
        }
        for path in ["etc/above", "host"] {
            let error = read(&root, path).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::NotFound, "{path}");
        }
    }

    #[test]
    fn only_plain_files_are_read() {
        let root = tempfile::tempdir().unwrap();
        let pipe = root.path().join("pipe");
        let name = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path and a mode.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        fs::create_dir(root.path().join("folder")).unwrap();
        symlink("folder", root.path().join("link")).unwrap();
        for path in ["pipe", "folder"] {
            assert!(read(root.path(), path).is_err(), "{path}");
        }
        assert!(is_real_folder(&root.path().join("folder")));
        assert!(!is_real_folder(&root.path().join("link")));
    }
}
