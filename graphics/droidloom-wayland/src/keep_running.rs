//! Apps whose task keeps running while the compositor hides their window
//! (`droidloom_contracts::keep_running`): droidloomd writes the list for
//! the user the presenter runs as, and the presenter follows it.
//!
//! xdg `suspended` says a window cannot be seen, and the presenter stops the
//! task behind it. On Denial a window is suspended only when the user
//! minimizes it or the lock screen covers it, and both stop the task, as on
//! a phone. Other compositors suspend a window for being out of sight:
//! Hyprland suspends every window on a hidden workspace. There an app on the
//! list keeps running.

use std::fs;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::PathBuf;

use droidloom_contracts::keep_running::{self, KeepRunning};

pub struct Kept {
    path: PathBuf,
    /// The file's folder, watched while it exists. Without it the file is
    /// read again each time a window is hidden.
    watch: Option<OwnedFd>,
    file: KeepRunning,
}

impl Kept {
    /// Reads the list of host user `uid` and watches it.
    pub fn load(uid: u32) -> Self {
        let path = keep_running::path(uid);
        let watch = path
            .parent()
            .filter(|folder| folder.is_dir())
            .and_then(|folder| crate::density::watch_folder(folder).ok());
        let mut kept = Self {
            path,
            watch,
            file: KeepRunning::default(),
        };
        kept.reload();
        kept
    }

    /// The watch to poll for readability.
    pub fn fd(&self) -> Option<RawFd> {
        self.watch.as_ref().map(AsRawFd::as_raw_fd)
    }

    /// Drains the watch and reads the list again; true when it changed.
    pub fn changed(&mut self) -> bool {
        if let Some(watch) = &self.watch {
            crate::density::drain(watch);
        }
        self.reload()
    }

    /// Reads the list again when nothing watches it, before a window hides.
    pub fn refresh_unwatched(&mut self) {
        if self.watch.is_none() {
            self.reload();
        }
    }

    fn reload(&mut self) -> bool {
        let read = fs::read(&self.path)
            .map(|bytes| KeepRunning::parse(&bytes))
            .unwrap_or_default();
        let changed = read != self.file;
        self.file = read;
        changed
    }

    /// Whether a hidden window of `package` stops its task. `denial`: the
    /// compositor is Denial, which hides a window only to pause it.
    pub fn stops(&self, package: &str, denial: bool) -> bool {
        stops(&self.file, package, denial)
    }
}

fn stops(file: &KeepRunning, package: &str, denial: bool) -> bool {
    denial || !file.keeps(package)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_listed_app_away_from_denial_keeps_running() {
        let mut file = KeepRunning::default();
        file.set("com.example.game", true);
        assert!(!stops(&file, "com.example.game", false));
        assert!(stops(&file, "com.example.game", true));
        assert!(stops(&file, "com.example.other", false));
    }
}
