//! Floors given through droidloomd.
//!
//! droidloomd on the host writes the floors Denial asks for an app's threads,
//! and gives each thread the largest floor anyone asks. A floor this service
//! wrote itself would replace droidloomd's, and droidloomd's next write would
//! replace it. So while droidloomd is connected, each floor goes there, with a
//! pidfd that names its thread across the pid namespaces; droidloomd takes it
//! as one more request. On connecting, droidloomd gets every floor in place.
//! Without droidloomd, or on a kernel without thread pidfds, the service
//! writes floors itself.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use droidloom_denial_ipc::identity::is_host_root;
use droidloom_denial_ipc::{IpcError, SeqPacket, SeqPacketListener};

/// The `socket` that init creates for the service.
pub const SOCKET: &str = "droidloom-power";
/// `PIDFD_THREAD`: the pidfd names one thread, not its process.
const PIDFD_THREAD: libc::c_int = libc::O_EXCL;

/// Where a floor went.
pub(crate) enum Asked {
    /// droidloomd has it.
    Sent,
    /// The thread has exited.
    Gone,
    /// droidloomd is not there: write these floors here.
    Local(Vec<(i32, u32)>),
}

#[derive(Default)]
struct Inner {
    link: Option<SeqPacket>,
    /// Every floor in place, so a new connection starts with them.
    asked: HashMap<i32, u32>,
}

/// The connection to droidloomd.
pub struct Relay {
    inner: Mutex<Inner>,
}

impl Relay {
    /// Listen on init's socket for droidloomd. None when init gave no socket.
    pub fn listen() -> Option<Arc<Self>> {
        let listener = match SeqPacketListener::from_android_init_socket(SOCKET) {
            Ok(listener) => listener,
            Err(error) => {
                eprintln!("Droidloom power: no {SOCKET} socket, floors stay here: {error}");
                return None;
            }
        };
        let relay = Arc::new(Self {
            inner: Mutex::new(Inner::default()),
        });
        let accepting = Arc::clone(&relay);
        std::thread::Builder::new()
            .name("power-relay".to_owned())
            .spawn(move || accepting.accept_forever(&listener))
            .map_err(|error| eprintln!("Droidloom power: relay thread: {error}"))
            .ok()?;
        Some(relay)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn accept_forever(&self, listener: &SeqPacketListener) -> ! {
        loop {
            let link = match listener.accept() {
                Ok(link) => link,
                Err(error) => {
                    eprintln!("Droidloom power: accept droidloomd: {error}");
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
            };
            // Only droidloomd may take the floors.
            if !link
                .peer_credentials()
                .is_ok_and(|peer| is_host_root(peer.uid))
            {
                continue;
            }
            let _ = link.set_io_timeout(Duration::from_secs(2));
            let mut inner = self.lock();
            let mut gone = Vec::new();
            let mut handed = true;
            for (&tid, &floor) in &inner.asked {
                match send(&link, tid, floor) {
                    Ok(()) => {}
                    Err(Failure::Gone) => gone.push(tid),
                    Err(Failure::Link(error)) => {
                        eprintln!("Droidloom power: droidloomd refused the floors: {error}");
                        handed = false;
                        break;
                    }
                }
            }
            for tid in gone {
                inner.asked.remove(&tid);
            }
            if handed {
                eprintln!(
                    "Droidloom power: droidloomd gives the floors ({} in place)",
                    inner.asked.len()
                );
                inner.link = Some(link);
            }
        }
    }

    /// Ask `floor` for `tid`; 0 gives it back.
    pub(crate) fn ask(&self, tid: i32, floor: u32) -> Asked {
        let mut inner = self.lock();
        if floor == 0 {
            inner.asked.remove(&tid);
        } else {
            inner.asked.insert(tid, floor);
        }
        let Some(link) = &inner.link else {
            return Asked::Local(vec![(tid, floor)]);
        };
        match send(link, tid, floor) {
            Ok(()) => Asked::Sent,
            Err(Failure::Gone) => {
                inner.asked.remove(&tid);
                Asked::Gone
            }
            Err(Failure::Link(error)) => {
                eprintln!("Droidloom power: droidloomd went away, floors stay here: {error}");
                inner.link = None;
                let mut local: Vec<(i32, u32)> = inner
                    .asked
                    .iter()
                    .map(|(&tid, &floor)| (tid, floor))
                    .collect();
                if floor == 0 {
                    local.push((tid, 0));
                }
                Asked::Local(local)
            }
        }
    }

    /// Whether droidloomd gives the floors now.
    pub fn connected(&self) -> bool {
        self.lock().link.is_some()
    }
}

enum Failure {
    Gone,
    Link(String),
}

/// One record: the floor as 4 little-endian bytes, and the thread's pidfd.
fn send(link: &SeqPacket, tid: i32, floor: u32) -> Result<(), Failure> {
    let pidfd = thread_pidfd(tid).map_err(|error| {
        if error.raw_os_error() == Some(libc::ESRCH) {
            Failure::Gone
        } else {
            Failure::Link(format!("pidfd of thread {tid}: {error}"))
        }
    })?;
    link.send_record(&floor.to_le_bytes(), &[pidfd.as_fd()])
        .map_err(|error: IpcError| Failure::Link(error.to_string()))
}

fn thread_pidfd(tid: i32) -> io::Result<OwnedFd> {
    // SAFETY: pidfd_open takes scalar arguments and returns a new descriptor.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, tid, PIDFD_THREAD) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel just returned this descriptor, owned from here on.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_floor_reaches_droidloomd_with_its_thread() {
        let (service, droidloomd) = SeqPacket::pair().unwrap();
        // SAFETY: gettid has no preconditions.
        let tid = unsafe { libc::gettid() };
        match send(&service, tid, 432) {
            Ok(()) => {}
            // Kernels before 6.9 have no thread pidfds.
            Err(Failure::Link(error)) if error.contains("Invalid argument") => return,
            Err(Failure::Link(error)) => panic!("{error}"),
            Err(Failure::Gone) => panic!("this thread is gone"),
        }
        let record = droidloomd.receive_record().unwrap();
        assert_eq!(record.bytes, 432_u32.to_le_bytes());
        assert_eq!(record.descriptors.len(), 1);
    }

    #[test]
    fn floors_stay_here_without_droidloomd_and_exited_threads_are_gone() {
        let relay = Relay {
            inner: Mutex::new(Inner::default()),
        };
        assert!(matches!(relay.ask(7, 300), Asked::Local(floors) if floors == [(7, 300)]));
        assert_eq!(relay.lock().asked[&7], 300);
        let (service, _droidloomd) = SeqPacket::pair().unwrap();
        relay.lock().link = Some(service);
        assert!(matches!(relay.ask(i32::MAX, 300), Asked::Gone));
        assert!(!relay.lock().asked.contains_key(&i32::MAX));
        assert!(relay.connected());
    }

    #[test]
    fn a_lost_link_hands_every_floor_back_here() {
        let relay = Relay {
            inner: Mutex::new(Inner::default()),
        };
        // SAFETY: gettid has no preconditions.
        let tid = unsafe { libc::gettid() };
        relay.lock().asked.insert(tid, 500);
        let (service, droidloomd) = SeqPacket::pair().unwrap();
        drop(droidloomd);
        relay.lock().link = Some(service);
        match relay.ask(tid, 0) {
            Asked::Local(floors) => assert_eq!(floors, [(tid, 0)]),
            Asked::Sent => panic!("sent to a closed peer"),
            Asked::Gone => panic!("this thread is gone"),
        }
        assert!(!relay.connected());
    }
}
