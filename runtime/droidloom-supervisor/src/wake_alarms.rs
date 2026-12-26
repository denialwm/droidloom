//! Android's wake alarms, armed by the host.
//!
//! Only the host's root may arm a timer that wakes the machine. So Android's
//! alarm service gets its two wake timers from here and waits on them as on
//! its own, but asks this end to arm them. The socket, a cell-private one
//! beside `spec.runtime_dir`, is there before Android starts;
//! `development.rs` mounts it at `/dev/socket/droidloom/alarm`.
//!
//! The host answers a connection with one byte and both timers, realtime
//! first. Each record after it arms one: 16 little-endian bytes, the timer
//! (`u32`), then the time of its clock as nanoseconds (`u32`) and seconds
//! (`i64`). The timers go when `system_server` does.
use std::fs;
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{PermissionsExt, chown};
use std::path::{Path, PathBuf};

use async_io::Async;
use droidloom_denial_ipc::identity::{AndroidIds, aid};
use droidloom_denial_ipc::{IpcError, SeqPacket, SeqPacketListener};
use futures_lite::future;

use super::host_lock::{self, Watch};
use crate::CellSpec;

const CLOCKS: [libc::clockid_t; 2] = [libc::CLOCK_REALTIME_ALARM, libc::CLOCK_BOOTTIME_ALARM];

/// The timer, nanoseconds and seconds of one alarm.
const RECORD: usize = 16;

/// Serves `spec`'s cell from before Android starts. With the rights of the
/// host's root, Android arms its own alarms.
pub(super) fn start(spec: &CellSpec) -> Option<Watch> {
    if !spec.isolated_root {
        return None;
    }
    let path = spec.runtime_dir.with_extension("alarm.sock");
    let listener = match listen(&path, AndroidIds::of_cell().host(aid::SYSTEM)) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("wake alarms unavailable: {error}");
            return None;
        }
    };
    spawn(path, listener, CLOCKS, host_lock::system_server)
}

fn listen(path: &Path, owner: u32) -> io::Result<SeqPacketListener> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = SeqPacketListener::bind(path).map_err(into_io)?;
    chown(path, Some(owner), Some(owner))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn spawn(
    path: PathBuf,
    listener: SeqPacketListener,
    clocks: [libc::clockid_t; 2],
    check: fn(&SeqPacket) -> Result<(), String>,
) -> Option<Watch> {
    host_lock::spawn("wake-alarms", move |stop| async move {
        let stopped = async {
            let _ = stop.readable().await;
            Ok(())
        };
        if let Err(error) = future::or(stopped, serve(listener, clocks, check)).await {
            eprintln!("wake alarms ended: {error}");
        }
        let _ = fs::remove_file(path);
    })
}

/// Serves one `system_server` after the other.
async fn serve(
    listener: SeqPacketListener,
    clocks: [libc::clockid_t; 2],
    check: fn(&SeqPacket) -> Result<(), String>,
) -> io::Result<()> {
    let listener = Async::new(listener)?;
    loop {
        let link = listener
            .read_with(|listener| listener.accept().map_err(into_io))
            .await?;
        let served = match check(&link) {
            Ok(()) => arm(link, clocks).await,
            Err(error) => Err(io::Error::other(error)),
        };
        if let Err(error) = served {
            eprintln!("wake alarms: {error}");
        }
    }
}

/// Hands the timers over and arms them as asked until the peer goes away.
async fn arm(link: SeqPacket, clocks: [libc::clockid_t; 2]) -> io::Result<()> {
    let timers = [timer(clocks[0])?, timer(clocks[1])?];
    link.send_record(&[0], &[timers[0].as_fd(), timers[1].as_fd()])
        .map_err(into_io)?;
    let link = Async::new(link)?;
    loop {
        let mut record = [0; RECORD];
        let received = link
            .read_with(|link| match link.receive_record_into(&mut record) {
                Ok(received) => Ok(received.bytes.len()),
                Err(IpcError::PeerClosed) => Ok(0),
                Err(error) => Err(into_io(error)),
            })
            .await?;
        let set = match received {
            0 => return Ok(()),
            RECORD => set(&timers, &record),
            _ => Err(io::ErrorKind::InvalidData.into()),
        };
        if let Err(error) = set {
            eprintln!("wake alarms: {record:02x?}: {error}");
        }
    }
}

fn timer(clock: libc::clockid_t) -> io::Result<OwnedFd> {
    // SAFETY: timerfd_create takes scalar arguments.
    let fd = unsafe { libc::timerfd_create(clock, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor returned by the kernel, owned from here on.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn set(timers: &[OwnedFd; 2], record: &[u8; RECORD]) -> io::Result<()> {
    let (words, seconds) = record.split_at(8);
    let word = |at: usize| u32::from_le_bytes(words[at..at + 4].try_into().expect("4 bytes"));
    let timer = usize::try_from(word(0))
        .ok()
        .and_then(|timer| timers.get(timer))
        .ok_or(io::ErrorKind::InvalidInput)?;
    let at = libc::itimerspec {
        it_interval: libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value: libc::timespec {
            tv_sec: i64::from_le_bytes(seconds.try_into().expect("8 bytes")),
            tv_nsec: word(4).into(),
        },
    };
    // SAFETY: the timer is owned by the caller and `at` lives for the call.
    let result = unsafe {
        libc::timerfd_settime(
            timer.as_raw_fd(),
            libc::TFD_TIMER_ABSTIME,
            &raw const at,
            std::ptr::null_mut(),
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn into_io(error: IpcError) -> io::Error {
    match error {
        IpcError::Io(error) => error,
        error => io::Error::other(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Clocks any user may set timers on.
    const CLOCKS: [libc::clockid_t; 2] = [libc::CLOCK_REALTIME, libc::CLOCK_BOOTTIME];

    fn own_uid() -> u32 {
        // SAFETY: credential query has no side effects.
        unsafe { libc::geteuid() }
    }

    #[test]
    fn android_waits_on_timers_the_host_arms() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let android = dir.path().join("android");
        let compiled = Command::new("c++")
            .args(["-std=c++20", "-Wall", "-Wextra", "-Werror", "-I"])
            .arg(repo.join("android/alarm/include"))
            .arg(repo.join("android/alarm/tests/host_alarms.cpp"))
            .arg("-o")
            .arg(&android)
            .status()
            .unwrap();
        assert!(compiled.success());
        // A fresh boot has no folder for it yet.
        let path = dir.path().join("cells/alarm.sock");
        let listener = listen(&path, own_uid()).unwrap();
        let watch = spawn(path.clone(), listener, CLOCKS, |_| Ok(())).unwrap();
        // A second system_server gets timers of its own.
        for _ in 0..2 {
            let output = Command::new(&android).arg(&path).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&output.stdout), "101101\n");
            assert!(output.status.success());
        }
        drop(watch);
        assert!(!path.exists());
        assert!(
            !Command::new(&android)
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn a_refused_peer_gets_no_timers_and_the_next_one_is_served() {
        static FIRST: AtomicBool = AtomicBool::new(true);
        let dir = tempfile::tempdir().unwrap();
        // A fresh boot has no folder for it yet.
        let path = dir.path().join("cells/alarm.sock");
        let listener = listen(&path, own_uid()).unwrap();
        let _watch = spawn(path.clone(), listener, CLOCKS, |_| {
            if FIRST.swap(false, Ordering::Relaxed) {
                Err("not system_server".into())
            } else {
                Ok(())
            }
        });
        let refused = SeqPacket::connect(&path).unwrap();
        assert!(matches!(
            refused.receive_record(),
            Err(IpcError::PeerClosed)
        ));
        let served = SeqPacket::connect(&path).unwrap();
        assert_eq!(served.receive_record().unwrap().descriptors.len(), 2);
    }

    #[test]
    fn only_a_whole_record_for_one_of_two_timers_arms() {
        let timers = [timer(CLOCKS[0]).unwrap(), timer(CLOCKS[1]).unwrap()];
        let record = |timer: u32, nanoseconds: u32, seconds: i64| {
            let mut record = [0; RECORD];
            record[..4].copy_from_slice(&timer.to_le_bytes());
            record[4..8].copy_from_slice(&nanoseconds.to_le_bytes());
            record[8..].copy_from_slice(&seconds.to_le_bytes());
            record
        };
        set(&timers, &record(1, 999_999_999, i64::from(i32::MAX))).unwrap();
        for wrong in [
            record(2, 0, 1),
            record(0, 1_000_000_000, 1),
            record(0, 0, -1),
        ] {
            assert!(set(&timers, &wrong).is_err());
        }
    }
}
