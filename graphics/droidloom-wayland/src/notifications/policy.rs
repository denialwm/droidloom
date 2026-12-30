//! What Denial's settings say about notifications: Do not disturb, silent mode,
//! and how strongly they vibrate. Android alone knows what a sound or a vibration is
//! for, so it is told, and holds its own back. Denial publishes the settings of
//! the running session in one file; on another desktop there is none, and
//! Android's notifications sound and vibrate as Android has them.

use std::{fs, os::fd::OwnedFd, path::PathBuf};

use async_io::Async;
use futures_lite::future;
use serde_json::Value;

use crate::density::{drain, watch_folder};

#[derive(Clone, Copy, Debug, PartialEq)]
struct Policy {
    do_not_disturb: bool,
    /// Calls and notifications vibrate and make no sound.
    silent: bool,
    /// A share of the strength the app asked for, 0 to 1.
    vibration: f64,
}

impl Policy {
    fn of(settings: &Value) -> Self {
        Self {
            do_not_disturb: settings["notifications"]["doNotDisturb"]
                .as_bool()
                .unwrap_or(false),
            silent: settings["sound"]["silent"].as_bool().unwrap_or(false),
            vibration: settings["sound"]["notificationVibration"]
                .as_f64()
                .unwrap_or(1.0)
                .clamp(0.0, 1.0),
        }
    }
}

/// Follows Denial's settings file.
pub(super) struct HostPolicy {
    file: Option<PathBuf>,
    /// The file's folder. None until Denial has made it.
    watch: Option<Async<OwnedFd>>,
    now: Policy,
}

impl HostPolicy {
    /// Denial's settings are in `runtime`, the user's `$XDG_RUNTIME_DIR`.
    pub(super) fn new(runtime: Option<PathBuf>) -> Self {
        let mut policy = Self {
            file: runtime.map(|runtime| runtime.join("denial/settings.json")),
            watch: None,
            now: Policy::of(&Value::Null),
        };
        policy.reload();
        policy
    }

    /// Reads the settings again; true when they say something else than before.
    pub(super) fn reload(&mut self) -> bool {
        // Before reading: a change after this wakes the watch.
        match &self.watch {
            Some(watch) => drain(watch.get_ref()),
            None => {
                self.watch = self
                    .file
                    .as_deref()
                    .and_then(|file| watch_folder(file.parent()?).ok())
                    .and_then(|watch| Async::new(watch).ok());
            }
        }
        let settings = self
            .file
            .as_deref()
            .and_then(|file| fs::read(file).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Value::Null);
        let read = Policy::of(&settings);
        let changed = read != self.now;
        self.now = read;
        changed
    }

    /// Whether the host vibrates in place of every sound.
    pub(super) fn silent(&self) -> bool {
        self.now.silent
    }

    /// Waits until the settings' folder changes; then call [`Self::reload`].
    pub(super) async fn touched(&self) {
        match &self.watch {
            Some(watch) if watch.readable().await.is_ok() => (),
            _ => future::pending().await,
        }
    }

    /// The message that tells Android.
    pub(super) fn message(&self) -> Value {
        serde_json::json!({
            "type": "policy",
            "do_not_disturb": self.now.do_not_disturb,
            "silent": self.now.silent,
            "vibration": self.now.vibration,
        })
    }
}
