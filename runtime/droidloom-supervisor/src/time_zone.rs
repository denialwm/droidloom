//! Android's time zone, which follows the host's. Android shares the host's
//! clock but keeps a zone of its own, `persist.sys.timezone`, which nothing
//! else sets in a cell: without this it stays on GMT.
//!
//! Once Android answers, the host's zone is set through `AlarmManager`, the
//! way `cmd alarm set-timezone` does, and again whenever the host's
//! `/etc/localtime` changes (`timedatectl set-timezone`, a new link). Android's
//! automatic time zone stays on, so its Settings show the zone without
//! offering another; the property persists across Android's own restarts.

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::process::Stdio;
use std::thread::JoinHandle;
use std::time::Duration;

use super::{ControlError, android_init_pid, diagnostics};
use crate::CellSpec;

/// Wait before trying again while Android does not answer yet.
const RETRY: Duration = Duration::from_secs(2);
const LOCALTIME: &str = "/etc/localtime";
/// Debian's older record of the zone, for a `/etc/localtime` that is a copy.
const TIMEZONE: &str = "/etc/timezone";

/// Keeps Android's time zone on the host's until dropped.
pub(super) struct TimeZoneWatch {
    stop: OwnedFd,
    thread: Option<JoinHandle<()>>,
}

impl Drop for TimeZoneWatch {
    fn drop(&mut self) {
        let value = 1_u64;
        // SAFETY: the eventfd is owned by self and the buffer is 8 bytes.
        unsafe { libc::write(self.stop.as_raw_fd(), (&raw const value).cast(), 8) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(super) fn start(spec: &CellSpec) -> Option<TimeZoneWatch> {
    // SAFETY: plain flag arguments; each result is checked by `owned`.
    let (inotify, stop) = match (
        owned(unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) }),
        owned(unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) }),
    ) {
        (Ok(inotify), Ok(stop)) => (inotify, stop),
        (Err(error), _) | (_, Err(error)) => {
            eprintln!("time zone watch unavailable: {error}");
            return None;
        }
    };
    // The zone files are replaced rather than written: watch their folder.
    let etc = CString::new("/etc").ok()?;
    let mask = libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE | libc::IN_DELETE;
    // SAFETY: a valid inotify descriptor and a NUL-terminated path.
    if unsafe { libc::inotify_add_watch(inotify.as_raw_fd(), etc.as_ptr(), mask) } < 0 {
        eprintln!(
            "time zone watch unavailable: {}",
            io::Error::last_os_error()
        );
        return None;
    }
    let wake = stop.try_clone().ok()?;
    let spec = spec.clone();
    let thread = std::thread::Builder::new()
        .name("time-zone".into())
        .spawn(move || run(&spec, &inotify, &wake))
        .ok()?;
    Some(TimeZoneWatch {
        stop,
        thread: Some(thread),
    })
}

fn run(spec: &CellSpec, inotify: &OwnedFd, stop: &OwnedFd) {
    // The zone Android has from us, and its init: a new cell starts over.
    let mut applied: Option<(u32, String)> = None;
    let mut last_error = String::new();
    loop {
        let wanted = host_zone();
        let mut pending = false;
        if let Some(zone) = wanted {
            match android_init_pid(spec) {
                Ok(Some(pid)) if applied.as_ref() != Some(&(pid, zone.clone())) => {
                    match set(pid, &zone) {
                        Ok(()) => {
                            eprintln!("Android's time zone is the host's, {zone}");
                            applied = Some((pid, zone));
                            last_error.clear();
                        }
                        Err(error) => {
                            // Until Android's framework answers, every try fails alike.
                            let error = error.to_string();
                            if error != last_error {
                                eprintln!("Android's time zone not set yet: {error}");
                                last_error = error;
                            }
                            pending = true;
                        }
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => pending = true,
            }
        }
        match wait(inotify, stop, pending.then_some(RETRY)) {
            Wake::Stop => return,
            Wake::Changed | Wake::Timeout => {}
        }
    }
}

enum Wake {
    Stop,
    Changed,
    Timeout,
}

/// Waits for `stop`, a change to the host's zone files, or `timeout`.
fn wait(inotify: &OwnedFd, stop: &OwnedFd, timeout: Option<Duration>) -> Wake {
    let mut fds = [
        libc::pollfd {
            fd: stop.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: inotify.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let timeout = timeout.map_or(-1, |timeout| {
        i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX)
    });
    loop {
        // SAFETY: two valid pollfds over descriptors owned for the whole call.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Wake::Stop;
        }
        if ready == 0 {
            return Wake::Timeout;
        }
        if fds[0].revents != 0 {
            return Wake::Stop;
        }
        return if read_changes(inotify) {
            Wake::Changed
        } else {
            Wake::Timeout
        };
    }
}

/// Drains the inotify queue; true when a zone file was among the changes.
fn read_changes(inotify: &OwnedFd) -> bool {
    let mut buffer = [0_u8; 4096];
    let mut changed = false;
    loop {
        // SAFETY: the buffer is valid for its whole length.
        let read = unsafe {
            libc::read(
                inotify.as_raw_fd(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        };
        let Ok(read) = usize::try_from(read) else {
            return changed;
        };
        if read == 0 {
            return changed;
        }
        let header = std::mem::size_of::<libc::inotify_event>();
        let mut offset = 0;
        while offset + header <= read {
            // SAFETY: the kernel wrote a whole event header at this offset.
            let event: libc::inotify_event =
                unsafe { std::ptr::read_unaligned(buffer[offset..].as_ptr().cast()) };
            let name_len = event.len as usize;
            let name = &buffer[offset + header..(offset + header + name_len).min(read)];
            let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
            changed |= name == b"localtime" || name == b"timezone";
            offset += header + name_len;
        }
    }
}

/// The host's zone, as a tz database name.
fn host_zone() -> Option<String> {
    fs::read_link(LOCALTIME)
        .ok()
        .and_then(|target| zone_from_link(&target))
        .or_else(|| {
            fs::read_to_string(TIMEZONE)
                .ok()
                .map(|text| text.trim().to_owned())
                .filter(|zone| valid(zone))
        })
}

/// `…/zoneinfo/Europe/Rome` names Europe/Rome; `posix/` and `right/` are the
/// same zones with other leap second rules.
fn zone_from_link(target: &Path) -> Option<String> {
    let target = target.to_str()?;
    let (_, zone) = target.rsplit_once("zoneinfo/")?;
    let zone = zone
        .strip_prefix("posix/")
        .or_else(|| zone.strip_prefix("right/"))
        .unwrap_or(zone);
    valid(zone).then(|| zone.to_owned())
}

/// A tz database name: letters, digits and `_+-`, in `/`-separated parts.
fn valid(zone: &str) -> bool {
    !zone.is_empty()
        && zone.len() <= 64
        && zone.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_+-".contains(&byte))
        })
}

/// Sets Android's zone and checks that Android took it: it keeps its old one
/// for a name it does not know.
fn set(pid: u32, zone: &str) -> Result<(), ControlError> {
    cell_command(pid, &["/system/bin/cmd", "alarm", "set-timezone", zone])?;
    let now = cell_command(pid, &["/system/bin/getprop", "persist.sys.timezone"])?;
    if now.trim() == zone {
        Ok(())
    } else {
        Err(ControlError::Invalid(format!(
            "Android kept {} for {zone}",
            now.trim()
        )))
    }
}

fn cell_command(pid: u32, args: &[&str]) -> Result<String, ControlError> {
    let mut command = droidloom_cpu_placement::command("timeout");
    command
        .args(["--kill-after=1s", "10s", "nsenter", "--target"])
        .arg(pid.to_string())
        .args([
            "--mount", "--uts", "--ipc", "--net", "--pid", "--cgroup", "--root", "--wd", "--env",
            "--",
        ])
        .args(args);
    diagnostics::capture_with_stdin(&mut command, Stdio::null())
}

fn owned(fd: i32) -> io::Result<OwnedFd> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor returned by the kernel, owned from here on.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(test)]
mod tests {
    use super::{valid, zone_from_link};
    use std::path::Path;

    #[test]
    fn zones_come_from_the_link() {
        let zone = |link: &str| zone_from_link(Path::new(link));
        assert_eq!(
            zone("/usr/share/zoneinfo/Europe/Rome").as_deref(),
            Some("Europe/Rome")
        );
        assert_eq!(
            zone("../usr/share/zoneinfo/America/Argentina/Buenos_Aires").as_deref(),
            Some("America/Argentina/Buenos_Aires")
        );
        assert_eq!(
            zone("/etc/zoneinfo/posix/Australia/Sydney").as_deref(),
            Some("Australia/Sydney")
        );
        assert_eq!(zone("/usr/share/zoneinfo/UTC").as_deref(), Some("UTC"));
        assert_eq!(
            zone("/usr/share/zoneinfo/Etc/GMT+10").as_deref(),
            Some("Etc/GMT+10")
        );
        assert_eq!(zone("/usr/share/zoneinfo/"), None);
        assert_eq!(zone("/etc/somewhere/else"), None);
    }

    #[test]
    fn only_tz_names_reach_android() {
        assert!(valid("Europe/Rome"));
        assert!(!valid("Europe/../Rome"));
        assert!(!valid("Europe/Rome; reboot"));
        assert!(!valid("/Europe/Rome"));
        assert!(!valid(""));
    }
}
