//! The floors of Android's power HAL, given with Denial's.
//!
//! The power HAL in the cell turns Android's hint sessions into floors for
//! the threads that make an app's frames. droidloomd gives Denial's floors to
//! the same threads, and a thread has one floor, so the HAL hands its floors
//! here: one record per floor on its `droidloom-power` socket, 4 little-endian
//! bytes and a pidfd that names the thread. Each thread then runs at the
//! largest floor asked (`cpu_floor::ask`). When the HAL goes away its floors
//! go with it; it hands every floor in place again when droidloomd reconnects.
use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};

use async_io::Async;
use droidloom_denial_ipc::identity::{AndroidIds, aid};
use droidloom_denial_ipc::{IpcError, SeqPacket};
use futures_lite::future;

use super::android_init_pid;
use super::cpu_floor::{self, Asker};
use super::host_lock::{self, RETRY, Watch};
use crate::CellSpec;

/// The HAL's socket in the cell, which init creates for Android's system user.
const SERVICE: &str = "dev/socket/droidloom-power";

pub(super) fn start(spec: &CellSpec) -> Option<Watch> {
    let spec = spec.clone();
    host_lock::spawn("power-relay", move |stop| async move {
        run(&spec, &stop).await;
    })
}

async fn run(spec: &CellSpec, stop: &Async<OwnedFd>) {
    loop {
        if let Some(link) = connect(spec) {
            let mut given = HashSet::new();
            let stopped = future::or(
                async {
                    let _ = stop.readable().await;
                    true
                },
                async {
                    if let Err(error) = relay(&link, &mut given).await {
                        eprintln!("power relay: {error}");
                    }
                    false
                },
            )
            .await;
            for tid in given {
                let _ = cpu_floor::ask(tid, Asker::Session, 0);
            }
            if stopped {
                return;
            }
        }
        let stopped = future::or(
            async {
                let _ = stop.readable().await;
                true
            },
            async {
                async_io::Timer::after(RETRY).await;
                false
            },
        )
        .await;
        if stopped {
            return;
        }
    }
}

/// Gives the HAL's floors until it goes away.
async fn relay(link: &Async<SeqPacket>, given: &mut HashSet<u32>) -> Result<(), String> {
    loop {
        link.readable().await.map_err(|error| error.to_string())?;
        let record = match link.get_ref().receive_record() {
            Ok(record) => record,
            Err(IpcError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(IpcError::PeerClosed) => return Ok(()),
            Err(error) => return Err(error.to_string()),
        };
        let (Ok(floor), [pidfd]) = (
            <[u8; 4]>::try_from(record.bytes.as_slice()),
            &record.descriptors[..],
        ) else {
            return Err("a record that is not one floor and one thread".into());
        };
        let floor = u32::from_le_bytes(floor);
        // A thread that exited has no number here.
        let Some(tid) = thread_of(pidfd) else {
            continue;
        };
        match cpu_floor::ask(tid, Asker::Session, floor) {
            Ok(_) if floor > 0 => {
                given.insert(tid);
            }
            Ok(_) => {
                given.remove(&tid);
            }
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {
                given.remove(&tid);
            }
            // A kernel without uclamp has no floors to give.
            Err(error) if error.raw_os_error() == Some(libc::EOPNOTSUPP) => {}
            Err(error) => eprintln!("power relay: floor {floor} for thread {tid}: {error}"),
        }
    }
}

/// The host number of the thread a pidfd names.
fn thread_of(pidfd: &OwnedFd) -> Option<u32> {
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd())).ok()?;
    info.lines()
        .find_map(|line| line.strip_prefix("Pid:"))?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|tid| *tid > 0)
}

fn connect(spec: &CellSpec) -> Option<Async<SeqPacket>> {
    let init = android_init_pid(spec).ok().flatten()?;
    let path = format!("/proc/{init}/root/{SERVICE}");
    let metadata = fs::symlink_metadata(&path).ok()?;
    let ids = AndroidIds::of_cell();
    if !metadata.file_type().is_socket()
        || metadata.uid() != ids.host(aid::SYSTEM)
        || metadata.mode() & 0o077 != 0
    {
        eprintln!("power relay: {SERVICE} has unsafe ownership or mode");
        return None;
    }
    let link = SeqPacket::connect(&path).ok()?;
    // The credentials of whoever listens: init, which creates the socket for
    // the service, or the service itself.
    let peer = ids.android(link.peer_credentials().ok()?.uid);
    if !matches!(peer, Some(aid::ROOT | aid::SYSTEM)) {
        return None;
    }
    Async::new(link).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::FromRawFd;

    #[test]
    fn a_thread_pidfd_names_its_host_thread() {
        // SAFETY: gettid has no arguments and cannot fail.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) } as u32;
        // SAFETY: pidfd_open takes scalar arguments and returns a new descriptor.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, tid, libc::O_EXCL) };
        if fd < 0 {
            // Kernels before 6.9 have no thread pidfds.
            return;
        }
        // SAFETY: the kernel just returned this descriptor.
        let pidfd = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
        assert_eq!(thread_of(&pidfd), Some(tid));
    }
}
