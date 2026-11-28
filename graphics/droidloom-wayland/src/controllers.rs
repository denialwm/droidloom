//! Host game controllers, opened here and handed to Android whole.
//!
//! Android's `/dev/input` stays empty: physical keyboards and pointers reach it
//! only through Denial's focus. A game controller has no Wayland protocol, so
//! the presenter opens its evdev node with the session's own access and passes
//! the descriptor; Android's input stack then maps, vibrates and lights it as
//! its own device. Only nodes with gamepad or joystick buttons are opened,
//! and none that also types letters or moves a pointer: Android would read
//! those keys and clicks itself, around Denial's focus.
//! Steam's virtual gamepad is skipped, as SDL skips it outside Steam games:
//! it mirrors a physical controller that Android already receives.

use std::collections::BTreeMap;
use std::ffi::{CString, OsStr};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const INPUT: &str = "/dev/input";
/// Linux `KEY_MAX`.
const KEY_MAX: usize = 0x2ff;
/// `BTN_JOYSTICK` through `BTN_THUMBR`: joystick and gamepad buttons.
const CONTROLLER_BUTTONS: std::ops::RangeInclusive<usize> = 0x120..=0x13e;
/// `BTN_TRIGGER_HAPPY1` through `BTN_TRIGGER_HAPPY40`.
const EXTRA_BUTTONS: std::ops::RangeInclusive<usize> = 0x2c0..=0x2e7;
/// The letter rows `KEY_Q`–`KEY_P`, `KEY_A`–`KEY_L`, `KEY_Z`–`KEY_M`.
const LETTERS: [std::ops::RangeInclusive<usize>; 3] = [16..=25, 30..=38, 44..=50];
/// `BTN_LEFT` (mice and touchpads) and `BTN_TOUCH` (touch surfaces).
const POINTER_BUTTONS: [usize; 2] = [0x110, 0x14a];
/// Steam Input's virtual gamepad: Valve's vendor and its virtual product.
const STEAM_VIRTUAL_GAMEPAD: (u16, u16) = (0x28de, 0x11ff);

/// A controller arriving with its descriptor, or leaving.
#[derive(Debug)]
pub enum Change {
    Added(u32, OwnedFd),
    Removed(u32),
}

pub struct Controllers {
    watch: Option<OwnedFd>,
    /// Opened controllers by node name (`event12`).
    open: BTreeMap<Vec<u8>, u32>,
    next: u32,
    changes: Vec<Change>,
}

impl Controllers {
    /// Watches `/dev/input` and opens the controllers already there.
    pub fn watch() -> Self {
        Self::watch_at(Path::new(INPUT))
    }

    fn watch_at(directory: &Path) -> Self {
        let watch = watch(directory)
            .map_err(|error| eprintln!("Droidloom cannot watch {}: {error}", directory.display()))
            .ok();
        let mut controllers = Self {
            watch,
            open: BTreeMap::new(),
            next: 1,
            changes: Vec::new(),
        };
        if let Ok(entries) = fs::read_dir(directory) {
            for entry in entries.flatten() {
                controllers.consider(directory, entry.file_name().as_bytes());
            }
        }
        controllers
    }

    /// The watch to poll for readability.
    pub fn fd(&self) -> Option<RawFd> {
        self.watch.as_ref().map(AsRawFd::as_raw_fd)
    }

    /// Drains the watch: nodes created, given their session access, or removed.
    pub fn readable(&mut self) {
        self.read_at(Path::new(INPUT));
    }

    fn read_at(&mut self, directory: &Path) {
        let Some(watch) = &self.watch else {
            return;
        };
        let raw = watch.as_raw_fd();
        let mut buffer = [0_u64; 512]; // Aligned for inotify_event.
        loop {
            // SAFETY: the buffer is writable for its byte length.
            let read = unsafe {
                libc::read(
                    raw,
                    buffer.as_mut_ptr().cast(),
                    std::mem::size_of_val(&buffer),
                )
            };
            let Ok(read) = usize::try_from(read) else {
                return; // EAGAIN once drained; any other error ends this turn.
            };
            // SAFETY: the kernel wrote `read` initialized bytes.
            let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), read) };
            let mut offset = 0;
            while offset + std::mem::size_of::<libc::inotify_event>() <= bytes.len() {
                // SAFETY: the kernel writes whole, aligned records.
                let event = unsafe {
                    bytes
                        .as_ptr()
                        .add(offset)
                        .cast::<libc::inotify_event>()
                        .read_unaligned()
                };
                let name_start = offset + std::mem::size_of::<libc::inotify_event>();
                let name_end = (name_start + event.len as usize).min(bytes.len());
                let name = &bytes[name_start..name_end];
                let name = &name[..name.iter().position(|b| *b == 0).unwrap_or(name.len())];
                if event.mask & libc::IN_DELETE != 0 {
                    if let Some(id) = self.open.remove(name) {
                        self.changes.push(Change::Removed(id));
                    }
                } else if event.mask & (libc::IN_CREATE | libc::IN_ATTRIB) != 0 {
                    self.consider(directory, name);
                }
                offset = name_end;
            }
        }
    }

    /// Changes since the last call.
    pub fn take(&mut self) -> Vec<Change> {
        std::mem::take(&mut self.changes)
    }

    fn consider(&mut self, directory: &Path, name: &[u8]) {
        if !name.starts_with(b"event") || self.open.contains_key(name) {
            return;
        }
        let path = directory.join(OsStr::from_bytes(name));
        // A new node is root's until udev grants the session access; its
        // attribute change brings it back here.
        let Some(fd) = open(&path) else {
            return;
        };
        if !is_controller(&fd) {
            return;
        }
        let id = self.next;
        self.next = self.next.checked_add(1).unwrap_or(1);
        eprintln!(
            "Droidloom controller {id}: {} ({})",
            device_name(&fd).unwrap_or_default(),
            path.display()
        );
        self.open.insert(name.to_vec(), id);
        self.changes.push(Change::Added(id, fd));
    }
}

fn watch(directory: &Path) -> io::Result<OwnedFd> {
    // SAFETY: plain syscall; the result is checked before it is owned.
    let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new descriptor owned by nobody else.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let path = CString::new(directory.as_os_str().as_bytes())?;
    // SAFETY: a live inotify descriptor and a NUL-terminated path.
    if unsafe {
        libc::inotify_add_watch(
            fd.as_raw_fd(),
            path.as_ptr(),
            libc::IN_CREATE | libc::IN_ATTRIB | libc::IN_DELETE,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

fn open(path: &Path) -> Option<OwnedFd> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // Read-write for rumble and lights, non-blocking for Android's reader.
    // A node granted only for reading still plays.
    for access in [libc::O_RDWR, libc::O_RDONLY] {
        // SAFETY: a NUL-terminated path; the result is checked.
        let raw = unsafe { libc::open(path.as_ptr(), access | libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if raw >= 0 {
            // SAFETY: a new descriptor owned by nobody else.
            return Some(unsafe { OwnedFd::from_raw_fd(raw) });
        }
    }
    None
}

/// `_IOC(_IOC_READ, 'E', nr, size)`, the same on every Linux architecture
/// Droidloom runs on.
const fn evdev_read(nr: u64, size: usize) -> u64 {
    (2 << 30) | ((size as u64) << 16) | ((b'E' as u64) << 8) | nr
}

fn is_controller(fd: &OwnedFd) -> bool {
    // EVIOCGID: bus, vendor, product, version.
    let mut id = [0_u16; 4];
    // SAFETY: the buffer is writable for the length encoded in the request.
    if unsafe { libc::ioctl(fd.as_raw_fd(), evdev_read(0x02, 8) as _, id.as_mut_ptr()) } < 0
        || (id[1], id[2]) == STEAM_VIRTUAL_GAMEPAD
    {
        return false;
    }
    let mut keys = [0_u8; KEY_MAX / 8 + 1];
    // EVIOCGBIT(EV_KEY, len)
    let request = evdev_read(0x20 + 1, keys.len());
    // SAFETY: the buffer is writable for the length encoded in the request.
    if unsafe { libc::ioctl(fd.as_raw_fd(), request as _, keys.as_mut_ptr()) } < 0 {
        return false;
    }
    let has = |code: usize| keys[code / 8] & (1 << (code % 8)) != 0;
    CONTROLLER_BUTTONS.chain(EXTRA_BUTTONS).any(has)
        && !LETTERS.into_iter().flatten().any(has)
        && !POINTER_BUTTONS.into_iter().any(has)
}

fn device_name(fd: &OwnedFd) -> Option<String> {
    let mut name = [0_u8; 128];
    // EVIOCGNAME(len)
    let request = evdev_read(0x06, name.len());
    // SAFETY: the buffer is writable for the length encoded in the request.
    let length = unsafe { libc::ioctl(fd.as_raw_fd(), request as _, name.as_mut_ptr()) };
    let length = usize::try_from(length).ok()?.min(name.len());
    let name = &name[..length];
    let name = &name[..name.iter().position(|b| *b == 0).unwrap_or(name.len())];
    Some(String::from_utf8_lossy(name).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_match_the_kernel_macros() {
        // EVIOCGBIT(EV_KEY, 96) and EVIOCGNAME(128) as linux/input.h builds them.
        assert_eq!(evdev_read(0x21, 96), 0x8060_4521);
        assert_eq!(evdev_read(0x06, 128), 0x8080_4506);
        assert_eq!(evdev_read(0x02, 8), 0x8008_4502); // EVIOCGID
    }

    /// Lists what this machine's `/dev/input` would hand to Android.
    #[test]
    #[ignore = "reads the host's input devices"]
    fn host_controllers() {
        let mut controllers = Controllers::watch();
        for change in controllers.take() {
            if let Change::Added(id, fd) = change {
                println!("{id}: {}", device_name(&fd).unwrap_or_default());
            }
        }
    }

    #[test]
    fn only_event_nodes_that_are_controllers_open_and_removal_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        // Ordinary files are neither evdev nodes nor controllers.
        fs::write(dir.path().join("event3"), b"").unwrap();
        fs::write(dir.path().join("js0"), b"").unwrap();
        let mut controllers = Controllers::watch_at(dir.path());
        assert!(controllers.fd().is_some());
        assert!(controllers.take().is_empty());
        // A node this watcher opened goes away: one removal, then nothing.
        controllers.open.insert(b"event9".to_vec(), 7);
        fs::write(dir.path().join("event9"), b"").unwrap();
        fs::remove_file(dir.path().join("event9")).unwrap();
        fs::remove_file(dir.path().join("event3")).unwrap();
        controllers.read_at(dir.path());
        let changes = controllers.take();
        assert!(matches!(changes.as_slice(), [Change::Removed(7)]));
        assert!(controllers.open.is_empty());
    }
}
