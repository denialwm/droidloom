//! Denial's CPU floor for the app that makes a window's frames.
//!
//! Denial asks a utilization floor (Linux `sched_util_min`) for the threads
//! that make a window's content: while the user interacts with the window,
//! and while a fullscreen window shows fewer frames than its rate. For an
//! Android window those are its app's threads, which run as the app's own
//! user; the presenter passes the floor on (`cpu_floor` request) and
//! droidloomd, which may change any thread, gives it to every ordinary
//! thread of the package's processes in the cell. Threads they start later
//! inherit it. Android's own boosts have no CPU controller in the cell, so
//! this is the one the app gets.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;

const UTIL_MAX: u32 = 1024;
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

/// Gives `utilization` (0..=1024) to every ordinary thread of `package`'s
/// processes for Android `user`, in the pid namespace of Android init
/// `init`. Returns how many threads took it.
pub(crate) fn apply(init: u32, package: &str, user: u32, utilization: u32) -> io::Result<usize> {
    if utilization > UTIL_MAX {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let namespace = fs::metadata(format!("/proc/{init}/ns/pid"))?.ino();
    let mut threads = 0;
    for entry in fs::read_dir("/proc")?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if !runs(pid, namespace, package, user) {
            continue;
        }
        let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for task in tasks.flatten() {
            let Some(tid) = task
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<libc::pid_t>().ok())
            else {
                continue;
            };
            // A thread that exited meanwhile, or a realtime one, keeps what
            // its owner chose.
            if set_floor(tid, utilization).unwrap_or(false) {
                threads += 1;
            }
        }
    }
    Ok(threads)
}

/// Whether host process `pid` is one of `package`'s processes for `user`
/// in the cell: its main one, named by the package, or another, named
/// `package:name`.
fn runs(pid: u32, namespace: u64, package: &str, user: u32) -> bool {
    let Ok(metadata) = fs::metadata(format!("/proc/{pid}")) else {
        return false;
    };
    if metadata.uid() / ANDROID_PER_USER_UID_RANGE != user {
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

/// Sets an ordinary thread's utilization floor, keeping its policy, nice
/// value and reset-on-fork. False for a thread of another policy.
fn set_floor(tid: libc::pid_t, utilization: u32) -> io::Result<bool> {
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
            | libc::SCHED_FLAG_UTIL_CLAMP_MIN) as u64,
        sched_util_min: utilization,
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
    fn a_package_names_its_main_process_and_its_others() {
        assert!(named(b"com.example.game", "com.example.game"));
        assert!(named(b"com.example.game:render", "com.example.game"));
        assert!(!named(b"com.example.gamer", "com.example.game"));
        assert!(!named(b"com.example", "com.example.game"));
    }

    #[test]
    fn this_thread_takes_a_floor_and_gives_it_back() {
        // SAFETY: gettid has no arguments and cannot fail.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) } as libc::pid_t;
        match set_floor(tid, 128) {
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
        assert!(set_floor(tid, 0).unwrap());
    }
}
