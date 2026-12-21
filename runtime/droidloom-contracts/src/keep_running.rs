//! Android apps that keep running while their window is hidden.
//!
//! A compositor marks a window it does not show as xdg `suspended`, and the
//! presenter then stops its Android task. Hyprland does so for every window
//! on a hidden workspace, which halts an online game there. The packages
//! named here keep running instead. On Denial, `suspended` means minimized
//! or covered by the lock screen, and the task stops all the same.
//!
//! droidloomd, as root, writes one file per host user when the user turns
//! the setting on or off for an app; the presenter, as that user, reads it
//! and follows its changes.

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// The folder below which each host user's file lives.
pub const ROOT: &str = "/var/lib/droidloom/users";
/// The file's name in the user's folder.
pub const FILE_NAME: &str = "keep-running-v1.json";

/// The file of host user `uid`.
#[must_use]
pub fn path(uid: u32) -> PathBuf {
    PathBuf::from(ROOT).join(uid.to_string()).join(FILE_NAME)
}

/// What the file holds.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeepRunning {
    /// Android packages of user 0 that keep running while hidden.
    #[serde(default)]
    pub packages: BTreeSet<String>,
}

impl KeepRunning {
    /// Reads the file's bytes; anything unreadable keeps nothing running.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Self {
        serde_json::from_slice(bytes).unwrap_or_default()
    }

    /// The file's bytes.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = serde_json::to_vec_pretty(self).unwrap_or_default();
        bytes.push(b'\n');
        bytes
    }

    /// Whether `package` keeps running while hidden.
    #[must_use]
    pub fn keeps(&self, package: &str) -> bool {
        self.packages.contains(package)
    }

    /// Turns the setting on or off for `package`; true when that changed it.
    pub fn set(&mut self, package: &str, on: bool) -> bool {
        if on {
            self.packages.insert(package.to_owned())
        } else {
            self.packages.remove(package)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_round_trips() {
        let mut keep = KeepRunning::default();
        assert!(keep.set("com.example.game", true));
        assert!(!keep.set("com.example.game", true));
        let read = KeepRunning::parse(&keep.to_bytes());
        assert!(read.keeps("com.example.game"));
        assert!(!read.keeps("com.example.other"));
        assert_eq!(read, keep);
    }

    #[test]
    fn a_broken_file_keeps_nothing_running() {
        assert_eq!(KeepRunning::parse(b"{"), KeepRunning::default());
        assert_eq!(KeepRunning::parse(b""), KeepRunning::default());
    }

    #[test]
    fn each_user_has_a_file() {
        assert_eq!(
            path(1000),
            PathBuf::from("/var/lib/droidloom/users/1000/keep-running-v1.json")
        );
    }
}
