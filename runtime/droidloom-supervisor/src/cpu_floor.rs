//! Denial's CPU floors for the app that makes a window's frames.
//!
//! Denial asks utilization floors (Linux `sched_util_min`) for the threads
//! that make a window's content. For an Android window those are its app's
//! threads, which run as the app's own user, so the presenter passes the
//! floors on and droidloomd, which may change any thread, gives them:
//!
//! - The package floor (`cpu_floor` request), while the user interacts with
//!   the window: every ordinary thread of the package's processes in the
//!   cell. Threads they start later inherit it.
//! - Thread floors (`thread_floors`), while the window is a game to Denial:
//!   Denial counts the cycles of the package's busy threads, from counters
//!   droidloomd opens (`content_counters`), and floors each to the clock
//!   its frames need.
//!
//! - Session floors, from Android's power HAL in the cell, which turns hint
//!   sessions into floors for the threads that make an app's frames
//!   (`power_relay`).
//!
//! A thread has one floor, so droidloomd is the one writer of them all
//! ([`ask`]): each thread runs at the largest floor asked.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::sync::{Mutex, PoisonError};

use droidloom_denial_ipc::identity::AndroidIds;

pub(crate) const UTIL_MAX: u32 = 1024;
const ANDROID_PER_USER_UID_RANGE: u32 = 100_000;

// Linux sched_attr version 1; libc exposes only the shorter version 0.
#[repr(C)]
#[derive(Default)]
struct SchedAttr {
    size: u32,
    sched_policy: u32,
    sched_flags: u64,
    sched_nice: i32,
    sched_priority: u32,
    sched_runtime: u64,
    sched_deadline: u64,
    sched_period: u64,
    sched_util_min: u32,
    sched_util_max: u32,
}

/// Who asks a thread's floor.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Asker {
    /// Denial, for every thread of the package the user interacts with.
    Package = 0,
    /// Denial, for one thread of a game, from the cycles of its frames.
    Content = 1,
    /// Android's power HAL, for a hint session's thread.
    Session = 2,
}

struct Asked {
    floors: [u32; 3],
    /// The game's ceiling for the thread, `UTIL_MAX` for none.
    ceiling: u32,
    /// The floor and ceiling written; `UNKNOWN` until droidloomd writes
    /// them. A thread inherits its creator's clamps, so a new one may have
    /// any.
    given: (u32, u32),
}

const UNKNOWN: (u32, u32) = (u32::MAX, u32::MAX);
const RELEASED: (u32, u32) = (0, UTIL_MAX);

/// Each clamped thread's requests and the clamps it has.
static ASKED: Mutex<BTreeMap<u32, Asked>> = Mutex::new(BTreeMap::new());
/// Past this many clamped threads, those that exited are forgotten.
const PRUNE_AT: usize = 2048;

/// `asker` asks `floor` for host thread `tid`, 0 for none; the thread gets
/// the largest floor asked. False for a thread that keeps its owner's choice
/// (`set_clamps`).
pub(crate) fn ask(tid: u32, asker: Asker, floor: u32) -> io::Result<bool> {
    ask_clamps(tid, asker, floor, UTIL_MAX)
}

/// As [`ask`]; for a game's thread (`Asker::Content`) also a `ceiling`,
/// which keeps the kernel's governor from running it past the clock its
/// frames need. A floor asked above the ceiling lifts it.
pub(crate) fn ask_clamps(tid: u32, asker: Asker, floor: u32, ceiling: u32) -> io::Result<bool> {
    if floor > UTIL_MAX || ceiling > UTIL_MAX {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let mut asked = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
    if asked.len() > PRUNE_AT {
        asked.retain(|tid, _| fs::exists(format!("/proc/{tid}")).unwrap_or(true));
    }
    let entry = asked.entry(tid).or_insert(Asked {
        floors: [0; 3],
        ceiling: UTIL_MAX,
        given: UNKNOWN,
    });
    entry.floors[asker as usize] = floor;
    if matches!(asker, Asker::Content) {
        entry.ceiling = if floor == 0 { UTIL_MAX } else { ceiling };
    }
    let floor = entry.floors.into_iter().max().unwrap_or(0);
    let wanted = (floor, entry.ceiling.max(floor));
    if wanted == entry.given {
        if wanted == RELEASED {
            asked.remove(&tid);
        }
        return Ok(true);
    }
    match set_clamps(tid as libc::pid_t, wanted.0, wanted.1) {
        Ok(applied) => {
            if wanted == RELEASED {
                asked.remove(&tid);
            } else {
                entry.given = wanted;
            }
            Ok(applied)
        }
        Err(error) => {
            if error.raw_os_error() == Some(libc::ESRCH) {
                asked.remove(&tid);
            }
            Err(error)
        }
    }
}

/// Every thread of `package`'s processes for Android `user`, in the pid
/// namespace of Android init `init`, as the host numbers them.
pub(crate) fn package_threads(init: u32, package: &str, user: u32) -> io::Result<Vec<u32>> {
    let ids = AndroidIds::of_cell();
    let namespace = fs::metadata(format!("/proc/{init}/ns/pid"))?.ino();
    let mut threads = Vec::new();
    for entry in fs::read_dir("/proc")?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if !runs(pid, ids, namespace, package, user) {
            continue;
        }
        let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        threads.extend(
            tasks
                .flatten()
                .filter_map(|task| task.file_name().to_str()?.parse::<u32>().ok()),
        );
    }
    Ok(threads)
}

/// The time thread `tid` has run so far (ns).
pub(crate) fn runtime(tid: u32) -> Option<u64> {
    fs::read_to_string(format!("/proc/{tid}/schedstat"))
        .ok()?
        .split_ascii_whitespace()
        .next()?
        .parse()
        .ok()
}

/// The perf types of the CPU cores' PMUs, when there are several kinds: a
/// counter of the generic type counts only on one of them.
pub(crate) fn core_pmus() -> Vec<u32> {
    let Ok(devices) = fs::read_dir("/sys/bus/event_source/devices") else {
        return Vec::new();
    };
    let mut types: Vec<u32> = devices
        .flatten()
        .filter(|device| device.path().join("cpus").exists())
        .filter_map(|device| {
            fs::read_to_string(device.path().join("type"))
                .ok()?
                .trim()
                .parse()
                .ok()
        })
        .collect();
    types.sort_unstable();
    if types.len() < 2 {
        types.clear();
    }
    types
}

/// `perf_event_attr` as of its first version, which every kernel takes.
#[repr(C)]
#[derive(Default)]
struct PerfEventAttr {
    kind: u32,
    size: u32,
    config: u64,
    sample_period: u64,
    sample_type: u64,
    read_format: u64,
    flags: u64,
    wakeup_events: u32,
    bp_type: u32,
    config1: u64,
}

const PERF_TYPE_HARDWARE: u32 = 0;
const PERF_COUNT_HW_CPU_CYCLES: u64 = 0;
const EXCLUDE_KERNEL: u64 = 1 << 5;
const EXCLUDE_HV: u64 = 1 << 6;
const PERF_FLAG_FD_CLOEXEC: libc::c_ulong = 1 << 3;

/// Counters of the user-space cycles `tid` spends, one for each kind of
/// core (`core_pmus`), or one generic counter.
pub(crate) fn cycle_counters(tid: u32, pmus: &[u32]) -> io::Result<Vec<OwnedFd>> {
    let configs: Vec<u64> = if pmus.is_empty() {
        vec![PERF_COUNT_HW_CPU_CYCLES]
    } else {
        pmus.iter()
            .map(|pmu| (u64::from(*pmu) << 32) | PERF_COUNT_HW_CPU_CYCLES)
            .collect()
    };
    configs
        .into_iter()
        .map(|config| {
            let attr = PerfEventAttr {
                kind: PERF_TYPE_HARDWARE,
                size: std::mem::size_of::<PerfEventAttr>() as u32,
                config,
                flags: EXCLUDE_KERNEL | EXCLUDE_HV,
                ..PerfEventAttr::default()
            };
            // SAFETY: attr is initialized and outlives the call; the
            // returned descriptor is owned once.
            let fd = unsafe {
                libc::syscall(
                    libc::SYS_perf_event_open,
                    &attr,
                    tid as libc::pid_t,
                    -1,
                    -1,
                    PERF_FLAG_FD_CLOEXEC,
                )
            };
            if fd < 0 {
                Err(io::Error::last_os_error())
            } else {
                // SAFETY: the kernel just returned this descriptor.
                Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
            }
        })
        .collect()
}

/// Whether host process `pid` is one of `package`'s processes for `user`
/// in the cell: its main one, named by the package, or another, named
/// `package:name`.
fn runs(pid: u32, ids: AndroidIds, namespace: u64, package: &str, user: u32) -> bool {
    let Ok(metadata) = fs::metadata(format!("/proc/{pid}")) else {
        return false;
    };
    if ids
        .android(metadata.uid())
        .is_none_or(|uid| uid / ANDROID_PER_USER_UID_RANGE != user)
    {
        return false;
    }
    if fs::metadata(format!("/proc/{pid}/ns/pid"))
        .ok()
        .map(|ns| ns.ino())
        != Some(namespace)
    {
        return false;
    }
    let Ok(command) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let name = command.split(|byte| *byte == 0).next().unwrap_or_default();
    named(name, package)
}

fn named(name: &[u8], package: &str) -> bool {
    name.strip_prefix(package.as_bytes())
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(b":"))
}

/// Takes back the clamps of `tids` that nobody asked. A thread starts with
/// its creator's clamps, so one created while its creator had a floor keeps
/// that floor for life, unasked, and pulls its cluster's clock up whenever it
/// runs: on Endfield 40 of 224 threads held 1024 and more held the floors
/// of the threads that made them, with nothing asking any of it. Threads
/// with a request in the table keep theirs.
pub(crate) fn release_unasked(tids: impl IntoIterator<Item = u32>) -> usize {
    let asked = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
    let mut released = 0;
    for tid in tids {
        if asked.contains_key(&tid) {
            continue;
        }
        let Some(clamps) = clamps_of(tid as libc::pid_t) else {
            continue;
        };
        if clamps != RELEASED && set_clamps(tid as libc::pid_t, 0, UTIL_MAX).unwrap_or(false) {
            released += 1;
        }
    }
    released
}

/// An ordinary thread's utilization floor and ceiling; None for one of
/// another policy, or one that exited.
fn clamps_of(tid: libc::pid_t) -> Option<(u32, u32)> {
    let size = std::mem::size_of::<SchedAttr>() as u32;
    let mut current = SchedAttr::default();
    // SAFETY: current is a writable sched_attr of the advertised size.
    if unsafe { libc::syscall(libc::SYS_sched_getattr, tid, &mut current, size, 0) } != 0 {
        return None;
    }
    (current.sched_policy == libc::SCHED_OTHER as u32)
        .then_some((current.sched_util_min, current.sched_util_max))
}

/// Sets an ordinary thread's utilization floor and ceiling, keeping its policy, nice
/// value and reset-on-fork. False for a thread of another policy: a
/// realtime one keeps what its owner chose.
fn set_clamps(tid: libc::pid_t, utilization: u32, ceiling: u32) -> io::Result<bool> {
    if utilization > UTIL_MAX || ceiling > UTIL_MAX {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let size = std::mem::size_of::<SchedAttr>() as u32;
    let mut current = SchedAttr::default();
    // SAFETY: current is a writable sched_attr of the advertised size.
    if unsafe { libc::syscall(libc::SYS_sched_getattr, tid, &mut current, size, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if current.sched_policy != libc::SCHED_OTHER as u32 {
        return Ok(false);
    }
    let attr = SchedAttr {
        size,
        sched_flags: (libc::SCHED_FLAG_KEEP_POLICY
            | libc::SCHED_FLAG_KEEP_PARAMS
            | libc::SCHED_FLAG_UTIL_CLAMP_MIN
            | libc::SCHED_FLAG_UTIL_CLAMP_MAX) as u64,
        sched_util_min: utilization,
        sched_util_max: ceiling,
        ..SchedAttr::default()
    };
    // SAFETY: attr is initialized and outlives the call; tid names one task.
    if unsafe { libc::syscall(libc::SYS_sched_setattr, tid, &attr, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_floor_nobody_asked_is_taken_back() {
        // SAFETY: gettid has no arguments and cannot fail.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) } as u32;
        match set_clamps(tid as libc::pid_t, 64, UTIL_MAX) {
            Ok(true) => {}
            // No uclamp in this kernel, or not allowed here.
            _ => return,
        }
        assert_eq!(release_unasked([tid]), 1);
        assert_eq!(clamps_of(tid as libc::pid_t), Some(RELEASED));
        assert_eq!(release_unasked([tid]), 0);
    }

    #[test]
    fn a_package_names_its_main_process_and_its_others() {
        assert!(named(b"com.example.game", "com.example.game"));
        assert!(named(b"com.example.game:render", "com.example.game"));
        assert!(!named(b"com.example.gamer", "com.example.game"));
        assert!(!named(b"com.example", "com.example.game"));
    }

    #[test]
    fn a_thread_runs_at_the_largest_floor_asked() {
        std::thread::spawn(|| {
            // SAFETY: gettid has no arguments and cannot fail.
            let tid = unsafe { libc::syscall(libc::SYS_gettid) } as u32;
            if ask(tid, Asker::Package, 200).is_err() {
                // A kernel without uclamp.
                return;
            }
            ask(tid, Asker::Session, 500).unwrap();
            ask(tid, Asker::Content, 300).unwrap();
            assert_eq!(util_min(tid), 500);
            ask(tid, Asker::Session, 0).unwrap();
            assert_eq!(util_min(tid), 300);
            ask(tid, Asker::Content, 0).unwrap();
            ask(tid, Asker::Package, 0).unwrap();
            assert_eq!(util_min(tid), 0);
            // A game's ceiling, lifted by a larger floor, gone with the
            // game's floor.
            ask_clamps(tid, Asker::Content, 300, 350).unwrap();
            assert_eq!(util_clamps(tid), (300, 350));
            ask(tid, Asker::Session, 500).unwrap();
            assert_eq!(util_clamps(tid), (500, 500));
            ask(tid, Asker::Session, 0).unwrap();
            ask(tid, Asker::Content, 0).unwrap();
            assert_eq!(util_clamps(tid), (0, UTIL_MAX));
            assert!(!ASKED.lock().unwrap().contains_key(&tid));
        })
        .join()
        .unwrap();
    }

    fn util_min(tid: u32) -> u32 {
        util_clamps(tid).0
    }

    fn util_clamps(tid: u32) -> (u32, u32) {
        let mut attr = SchedAttr::default();
        let size = std::mem::size_of::<SchedAttr>() as u32;
        // SAFETY: attr is writable storage of the advertised size.
        let result = unsafe { libc::syscall(libc::SYS_sched_getattr, tid, &raw mut attr, size, 0) };
        assert_eq!(result, 0);
        (attr.sched_util_min, attr.sched_util_max)
    }

    #[test]
    fn this_thread_takes_a_floor_and_gives_it_back() {
        // SAFETY: gettid has no arguments and cannot fail.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) } as libc::pid_t;
        match set_clamps(tid, 128, UTIL_MAX) {
            Ok(applied) => assert!(applied),
            // A kernel without uclamp refuses the flag.
            Err(error) => {
                assert!(matches!(
                    error.raw_os_error(),
                    Some(libc::EOPNOTSUPP | libc::EINVAL | libc::EPERM)
                ));
                return;
            }
        }
        assert!(set_clamps(tid, 0, UTIL_MAX).unwrap());
    }

    #[test]
    fn this_thread_has_a_runtime_and_maybe_a_counter() {
        // SAFETY: gettid has no arguments and cannot fail.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) } as u32;
        assert!(runtime(tid).is_some());
        // A host without a PMU, or with perf events refused, has none.
        if let Ok(counters) = cycle_counters(tid, &core_pmus()) {
            assert!(!counters.is_empty());
        }
    }
}
