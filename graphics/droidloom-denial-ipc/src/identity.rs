//! Who is at the other end of a connection between Android and the host.
//!
//! The kernel names a peer's user in the numbers of the process that asks, and
//! one of Android's users need not have the same number on both sides. So
//! neither side compares a peer with a number of its own: the host asks
//! [`AndroidIds`] for one of Android's users, and Android asks
//! [`is_host_root`]. A connection that stays on one side has one set of
//! numbers and needs neither.

use std::io;
use std::mem;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::ptr;
use std::sync::OnceLock;

/// Android's users and groups, by their numbers inside the cell.
pub mod aid {
    /// Android's root.
    pub const ROOT: u32 = 0;
    /// `system_server` and the services that run as Android's system user.
    pub const SYSTEM: u32 = 1000;
    /// Android's GNSS service.
    pub const GPS: u32 = 1021;
    /// Android's audio server.
    pub const AUDIOSERVER: u32 = 1041;
    /// Android's camera provider.
    pub const CAMERASERVER: u32 = 1047;
    /// Android's own `nobody`, which `KeyMint` runs as.
    pub const NOBODY: u32 = 9999;
}

/// What the kernel calls a user that has no number in the asking process's
/// user namespace: `DEFAULT_OVERFLOWUID` in linux/highuid.h.
const UNMAPPED_UID: u32 = 65534;

/// Credentials authenticated by the kernel for a connected local peer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PeerCredentials {
    /// Peer process ID at connection time.
    pub pid: u32,
    /// Effective peer user ID.
    pub uid: u32,
    /// Effective peer group ID.
    pub gid: u32,
}

/// Who connected to, or listens behind, a connected Unix socket.
///
/// # Errors
///
/// Propagates `SO_PEERCRED` failure or a malformed kernel response.
pub fn peer_credentials(socket: &impl AsFd) -> io::Result<PeerCredentials> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let size = mem::size_of::<libc::ucred>();
    let mut length = libc::socklen_t::try_from(size).map_err(io::Error::other)?;
    // SAFETY: the kernel writes at most `length` bytes, the size of the live
    // `credentials`, and the borrowed descriptor stays open for the call.
    let result = unsafe {
        libc::getsockopt(
            socket.as_fd().as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            ptr::from_mut(&mut credentials).cast(),
            &raw mut length,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    if usize::try_from(length).ok() != Some(size) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(PeerCredentials {
        pid: u32::try_from(credentials.pid).map_err(io::Error::other)?,
        uid: credentials.uid,
        gid: credentials.gid,
    })
}

/// Where droidloomd writes the numbers of the running cell's users.
const PUBLISHED: &str = "/run/droidloom/android-ids";

/// The numbers Android's users and groups have on the host: `count` of them,
/// in order, from `start`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AndroidIds {
    start: u32,
    count: u32,
}

impl AndroidIds {
    /// Android's own numbers: its root is the host's root.
    pub const HOST: Self = Self::new(0, u32::MAX);

    /// Numbers no host gives a user, for Android's users 0 to 99. The network
    /// programs in `bpf/progs/netd.c` know where they start.
    pub const ISOLATED: Self = Self::new(1_900_000_000, 10_000_000);

    /// `count` numbers from `start`.
    ///
    /// # Panics
    ///
    /// When the last of them does not fit a user number.
    pub const fn new(start: u32, count: u32) -> Self {
        assert!(start.checked_add(count).is_some());
        Self { start, count }
    }

    /// The numbers the running cell has, or the last one had. A cell can start
    /// with others while this process runs: ask for each connection.
    pub fn of_cell() -> Self {
        std::fs::read_to_string(PUBLISHED)
            .ok()
            .and_then(|text| Self::parse(&text))
            .unwrap_or(Self::HOST)
    }

    /// droidloomd: these are the numbers of the cell about to start.
    ///
    /// # Errors
    ///
    /// Propagates a failure to write the file.
    pub fn publish(self) -> io::Result<()> {
        self.publish_at(Path::new(PUBLISHED))
    }

    fn publish_at(self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let fresh = path.with_extension("new");
        std::fs::write(&fresh, format!("{} {}\n", self.start, self.count))?;
        std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(0o644))?;
        std::fs::rename(fresh, path)
    }

    fn parse(text: &str) -> Option<Self> {
        let (start, count) = text.trim_end().split_once(' ')?;
        let (start, count) = (start.parse::<u32>().ok()?, count.parse().ok()?);
        start.checked_add(count)?;
        Some(Self { start, count })
    }

    /// The `uid_map` and `gid_map` of a user namespace with these numbers.
    /// 65534 has none: inside, that is everyone who is not Android's.
    pub fn map(self) -> String {
        let (start, after) = (self.start, UNMAPPED_UID + 1);
        format!(
            "0 {start} {UNMAPPED_UID}\n{after} {} {}\n",
            start + after,
            self.count - after
        )
    }

    /// The host's number for Android's user or group `android`.
    ///
    /// # Panics
    ///
    /// When the cell has no such user.
    pub const fn host(self, android: u32) -> u32 {
        assert!(android < self.count);
        self.start + android
    }

    /// Android's number for the host's user or group `host`, when it is one of
    /// Android's.
    pub const fn android(self, host: u32) -> Option<u32> {
        match host.checked_sub(self.start) {
            Some(android) if android < self.count => Some(android),
            _ => None,
        }
    }
}

/// On the host: whether `socket` leads to Android's user `android`.
///
/// # Errors
///
/// As [`peer_credentials`].
pub fn is_android(socket: &impl AsFd, android: u32) -> io::Result<bool> {
    Ok(peer_credentials(socket)?.uid == AndroidIds::of_cell().host(android))
}

/// That this process can tell each of `uids` apart. A service unit that gives
/// it a user namespace makes the kernel name them all as one unmapped user.
///
/// # Errors
///
/// Names the first of `uids` without a number in this process's user
/// namespace, and propagates a failure to read the map.
pub fn check_visible(uids: &[u32]) -> io::Result<()> {
    let map = parse_map(&std::fs::read_to_string("/proc/self/uid_map")?)?;
    match hidden(&map, uids) {
        None => Ok(()),
        Some(uid) => Err(io::Error::other(format!(
            "peer UID {uid} is not mapped in this service's user namespace; \
             remove filesystem/user namespacing from its unit"
        ))),
    }
}

/// The first of `uids` that no line of `map` numbers.
fn hidden(map: &[[u32; 3]], uids: &[u32]) -> Option<u32> {
    let numbered = |uid: u32| {
        map.iter()
            .any(|[inside, _, count]| uid.checked_sub(*inside).is_some_and(|at| at < *count))
    };
    uids.iter().copied().find(|uid| !numbered(*uid))
}

/// The lines of a `/proc/self/uid_map`: first number inside, first number
/// outside, how many.
fn parse_map(text: &str) -> io::Result<Vec<[u32; 3]>> {
    text.lines()
        .map(|line| {
            line.split_whitespace()
                .map(|field| field.parse().ok())
                .collect::<Option<Vec<u32>>>()
                .and_then(|fields| fields.try_into().ok())
                .ok_or_else(|| io::Error::other("invalid user namespace map"))
        })
        .collect()
}

/// Inside Android: whether `peer_uid` is droidloomd, the host's root.
///
/// In a cell with numbers of its own, Android sees every user of the host as
/// the same unmapped one. A service that asks this listens on a socket only
/// Android's root or system can reach, which of the host's users leaves root.
pub fn is_host_root(peer_uid: u32) -> bool {
    static HOST_ROOT: OnceLock<u32> = OnceLock::new();
    peer_uid
        == *HOST_ROOT.get_or_init(|| {
            std::fs::read_to_string("/proc/self/uid_map")
                .and_then(|text| parse_map(&text))
                .map_or(UNMAPPED_UID, |map| host_root(&map))
        })
}

/// What a process with this map calls the root of the user namespace around
/// its own.
fn host_root(map: &[[u32; 3]]) -> u32 {
    map.iter()
        .find(|[_, outside, count]| *outside == 0 && *count != 0)
        .map_or(UNMAPPED_UID, |[inside, ..]| *inside)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_numbers_androids_users_in_order_from_the_start() {
        let ids = AndroidIds::ISOLATED;
        assert_eq!(ids.host(aid::ROOT), 1_900_000_000);
        assert_eq!(ids.host(aid::SYSTEM), 1_900_001_000);
        assert_eq!(ids.android(1_900_001_000), Some(aid::SYSTEM));
        assert_eq!(ids.android(1_909_999_999), Some(9_999_999));
        // The host's root, its first user and the number after the last.
        for host in [0, 1000, 1_899_999_999, 1_910_000_000, UNMAPPED_UID] {
            assert_eq!(ids.android(host), None, "{host}");
        }
    }

    #[test]
    fn a_namespace_has_every_number_but_the_unmapped_one() {
        let map = parse_map(&AndroidIds::ISOLATED.map()).unwrap();
        let host = |user: u32| {
            map.iter().find_map(|[inside, outside, count]| {
                let at = user.checked_sub(*inside)?;
                (at < *count).then_some(outside + at)
            })
        };
        for user in [0, 1000, 65533, 65535, 1_010_234, 9_999_999] {
            assert_eq!(host(user), Some(AndroidIds::ISOLATED.host(user)), "{user}");
        }
        assert_eq!(host(UNMAPPED_UID), None);
        assert_eq!(host(10_000_000), None);
        assert_eq!(host_root(&map), UNMAPPED_UID);
    }

    #[test]
    fn the_network_programs_know_where_the_numbers_start() {
        let patch = include_str!("../../../android/aosp-patches/0009-netd-bpf-pid-namespace.patch");
        let first = AndroidIds::ISOLATED.host(aid::ROOT);
        assert!(patch.contains(&format!("DROIDLOOM_FIRST_HOST_ID = {first};")));
        // Android divides a user's number by this many to tell its user apart.
        assert_eq!(first % 100_000, 0);
    }

    #[test]
    fn the_running_cells_numbers_are_read_back() {
        let directory = std::env::temp_dir().join(format!("droidloom-ids-{}", std::process::id()));
        let path = directory.join("android-ids");
        for ids in [AndroidIds::ISOLATED, AndroidIds::HOST] {
            ids.publish_at(&path).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert_eq!(AndroidIds::parse(&text), Some(ids));
        }
        std::fs::remove_dir_all(directory).unwrap();
        for text in ["", "0", "1 4294967295", "a 1", "1900000000 1 1"] {
            assert_eq!(AndroidIds::parse(text), None, "{text}");
        }
    }

    #[test]
    fn a_cell_without_numbers_of_its_own_has_the_hosts() {
        let ids = AndroidIds::HOST;
        for user in [aid::ROOT, aid::SYSTEM, aid::NOBODY, 1_010_234] {
            assert_eq!(ids.host(user), user);
            assert_eq!(ids.android(user), Some(user));
        }
    }

    #[test]
    fn android_reads_the_hosts_root_from_its_own_map() {
        let root = |text| host_root(&parse_map(text).unwrap());
        assert_eq!(root("         0          0 4294967295\n"), 0);
        assert_eq!(root("0 1900000000 1100000\n"), UNMAPPED_UID);
        assert_eq!(root("0 100000 65536\n70000 0 1\n"), 70000);
        assert_eq!(root(""), UNMAPPED_UID);
    }

    #[test]
    fn a_service_sees_the_users_its_own_map_numbers() {
        let hidden = |text, uid| hidden(&parse_map(text).unwrap(), &[uid]);
        assert_eq!(hidden("0 0 4294967295\n", 1041), None);
        assert_eq!(hidden("1000 1000 1\n", 1041), Some(1041));
        assert_eq!(hidden("1000 1000 1\n1041 1041 1\n", 1041), None);
        assert_eq!(hidden("1041 1041 1\n", 1042), Some(1042));
        assert_eq!(hidden("", 0), Some(0));
        for text in ["1000 1000", "0 0 4294967296", "0 0 invalid", "0 0 1 1"] {
            assert!(parse_map(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_peer_is_one_of_androids_users_by_its_number_on_the_host() {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        // SAFETY: credential query has no side effects.
        let own = unsafe { libc::geteuid() };
        assert_eq!(peer_credentials(&ours).unwrap().uid, own);
        assert_eq!(peer_credentials(&theirs).unwrap().pid, std::process::id());
        let ids = AndroidIds::of_cell();
        let ours_is = |user| is_android(&ours, user).unwrap();
        assert_eq!(ours_is(aid::SYSTEM), ids.host(aid::SYSTEM) == own);
        assert!(ids.android(own).is_none_or(ours_is));
        check_visible(&[own]).unwrap();
    }
}
