//! Inherited protection for filesystems shared with the host.
//!
//! This is a narrow filesystem policy, not a complete Android sandbox. Install
//! it while the namespace leader still has CAP_SYS_ADMIN; do not set NNP on
//! Android, whose services use executable capabilities. Children cannot remove
//! this filter. Both native and compat syscall ABIs are covered.
//!
//! The same filter hands four native calls to `host_calls`: one filter per
//! process is what every call of Android pays for already.

use std::io;
use std::os::fd::{FromRawFd, OwnedFd};

const LD: u16 = 0x20;
const JEQ: u16 = 0x15;
const JSET: u16 = 0x45;
const AND: u16 = 0x54;
const RET: u16 = 0x06;
const ALLOW: u32 = 0x7fff_0000;
const DENY: u32 = 0x0005_0000 | libc::EPERM as u32;
const NOTIFY: u32 = libc::SECCOMP_RET_USER_NOTIF;
const ENOSYS: u32 = 0x0005_0000 | libc::ENOSYS as u32;

fn ins(code: u16, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
    libc::sock_filter { code, jt, jf, k }
}

fn abi_policy(ioctl: u32, mount: u32, quota: u32) -> Vec<libc::sock_filter> {
    let mut code = vec![ins(LD, 0, 0, 0), ins(AND, 0, 0, 0x3fff_ffff)];
    for nr in [quota, 443] {
        // quotactl_fd uses the common new syscall numbering.
        code.extend([ins(JEQ, 0, 1, nr), ins(RET, 0, 0, DENY)]);
    }
    // fsconfig(FSCONFIG_CMD_RECONFIGURE) can change a shared superblock.
    code.extend([
        ins(JEQ, 0, 4, 431),
        ins(LD, 0, 0, 24),
        ins(JEQ, 0, 1, 7),
        ins(RET, 0, 0, DENY),
        ins(RET, 0, 0, ALLOW),
    ]);
    // A bind remount changes mount flags only; ordinary remount changes the
    // superblock. Android may still mount its private tmpfs/FUSE/APEX trees.
    code.extend([
        ins(JEQ, 0, 5, mount),
        ins(LD, 0, 0, 40),
        ins(JSET, 0, 2, libc::MS_REMOUNT as u32),
        ins(JSET, 1, 0, libc::MS_BIND as u32),
        ins(RET, 0, 0, DENY),
        ins(RET, 0, 0, ALLOW),
        ins(JEQ, 1, 0, ioctl),
        ins(RET, 0, 0, ALLOW),
        ins(LD, 0, 0, 24),
        ins(AND, 0, 0, 0xffff),
    ]);
    // Match type/number independently of argument size (native/compat) and
    // direction. Keep per-file fscrypt, flags, FIEMAP, FICLONE and DRM intact.
    for request in [
        0x5877, 0x5878, 0x5879, 0x587d, // freeze, thaw, trim, shutdown
        0x6607, 0x6608, 0x6610, 0x6611, // ext4 resize/group/boot inode swap
        0x662b, 0x662c, 0x662e, // checkpoint, UUID, superblock tuning
        0x9432, // filesystem label
        0xf506, 0xf50a, 0xf50b, 0xf510, // f2fs GC/flush/resize
    ] {
        code.extend([ins(JEQ, 0, 1, request), ins(RET, 0, 0, DENY)]);
    }
    code.push(ins(RET, 0, 0, ALLOW));
    code
}

/// The calls `host_calls` makes, before `policy`'s own.
fn with_host_calls(mut policy: Vec<libc::sock_filter>) -> Vec<libc::sock_filter> {
    let calls = [
        ins(JEQ, 4, 0, libc::SYS_process_madvise as u32),
        ins(JEQ, 3, 0, libc::SYS_mlock as u32),
        ins(JEQ, 2, 0, libc::SYS_mlock2 as u32),
        ins(JEQ, 1, 0, libc::SYS_mlockall as u32),
        ins(JEQ, 0, 1, libc::SYS_setrlimit as u32),
        ins(RET, 0, 0, NOTIFY),
        // Thread 0 is the caller, which may always leave realtime.
        ins(JEQ, 0, 8, libc::SYS_sched_setscheduler as u32),
        ins(LD, 0, 0, 16),
        ins(JEQ, 0, 4, 0),
        ins(LD, 0, 0, 24),
        ins(AND, 0, 0, !(libc::SCHED_RESET_ON_FORK as u32)),
        ins(JEQ, 1, 0, libc::SCHED_FIFO as u32),
        ins(JEQ, 0, 1, libc::SCHED_RR as u32),
        ins(RET, 0, 0, NOTIFY),
        ins(RET, 0, 0, ALLOW),
    ];
    // Socket options are set all the time, a forced buffer hardly ever.
    let forced_buffers = [
        ins(JEQ, 0, 7, libc::SYS_setsockopt as u32),
        ins(LD, 0, 0, 24),
        ins(JEQ, 0, 4, libc::SOL_SOCKET as u32),
        ins(LD, 0, 0, 32),
        ins(JEQ, 1, 0, libc::SO_SNDBUFFORCE as u32),
        ins(JEQ, 0, 1, libc::SO_RCVBUFFORCE as u32),
        ins(RET, 0, 0, NOTIFY),
        ins(RET, 0, 0, ALLOW),
    ];
    // After the two instructions that load the number.
    policy.splice(2..2, calls.into_iter().chain(forced_buffers));
    policy
}

fn program(host_calls: bool) -> Vec<libc::sock_filter> {
    #[cfg(target_arch = "x86_64")]
    let (native_arch, compat_arch, native) = (0xc000_003e, 0x4000_0003, abi_policy(16, 165, 179));
    #[cfg(target_arch = "aarch64")]
    let (native_arch, compat_arch, native) = (0xc000_00b7, 0x4000_0028, abi_policy(29, 40, 60));
    let native = if host_calls {
        with_host_calls(native)
    } else {
        native
    };
    let compat = abi_policy(54, 21, 131);
    let mut code = vec![
        ins(LD, 0, 0, 4),
        ins(JEQ, 0, native.len() as u8, native_arch),
    ];
    code.extend(native);
    code.push(ins(JEQ, 0, compat.len() as u8, compat_arch));
    code.extend(compat);
    code.push(ins(RET, 0, 0, ENOSYS));
    code
}

/// Installs the filter without the calls `host_calls` makes.
pub(crate) fn install() -> io::Result<()> {
    seccomp(&program(false), 0).map(drop)
}

/// Installs the filter. The descriptor receives the calls for `host_calls`,
/// whose callers wait for the answer.
pub(crate) fn install_with_listener() -> io::Result<OwnedFd> {
    let code = program(true);
    let listener = libc::SECCOMP_FILTER_FLAG_NEW_LISTENER;
    // With the second flag, from Linux 5.19 on, a signal does not repeat a
    // call that is being made.
    let fd = seccomp(
        &code,
        listener | libc::SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV,
    )
    .or_else(|error| match error.raw_os_error() {
        Some(libc::EINVAL) => seccomp(&code, listener),
        _ => Err(error),
    })?;
    // SAFETY: a fresh descriptor returned by the kernel, owned from here on.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
}

fn seccomp(code: &[libc::sock_filter], flags: libc::c_ulong) -> io::Result<libc::c_long> {
    let filter = libc::sock_fprog {
        len: code.len() as u16,
        filter: code.as_ptr().cast_mut(),
    };
    // SAFETY: the kernel copies the bounded filter synchronously. This runs in
    // the single-threaded namespace child, before exec of Android init.
    let result = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            flags,
            &raw const filter,
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    fn evaluate(code: &[libc::sock_filter], nr: u32, args: [u64; 6]) -> u32 {
        let mut words = vec![nr, 0, 0, 0];
        for value in args {
            words.extend([value as u32, (value >> 32) as u32]);
        }
        let (mut pc, mut a) = (0, 0);
        loop {
            let op = code[pc];
            pc += 1;
            match op.code {
                LD => a = words[op.k as usize / 4],
                AND => a &= op.k,
                JEQ => pc += if a == op.k { op.jt } else { op.jf } as usize,
                JSET => pc += if a & op.k != 0 { op.jt } else { op.jf } as usize,
                RET => return op.k,
                _ => panic!("unexpected BPF instruction"),
            }
        }
    }

    #[test]
    fn native_and_compat_filesystem_operations() {
        for (ioctl, mount, quota) in [(16, 165, 179), (29, 40, 60), (54, 21, 131)] {
            let code = abi_policy(ioctl, mount, quota);
            for request in [0x8004587du64, 0xc0045877, 0xc0185879, 0x40086607] {
                assert_eq!(evaluate(&code, ioctl, [0, request, 0, 0, 0, 0]), DENY);
            }
            for request in [0x541b, 0xc0106440, 0xc020660b, 0x400c6613] {
                assert_eq!(evaluate(&code, ioctl, [0, request, 0, 0, 0, 0]), ALLOW);
            }
            assert_eq!(evaluate(&code, quota, [0; 6]), DENY);
            assert_eq!(evaluate(&code, 443, [0; 6]), DENY);
            assert_eq!(evaluate(&code, 431, [0, 7, 0, 0, 0, 0]), DENY);
            assert_eq!(evaluate(&code, 431, [0, 6, 0, 0, 0, 0]), ALLOW);
            assert_eq!(evaluate(&code, mount, [0, 0, 0, 32, 0, 0]), DENY);
            assert_eq!(evaluate(&code, mount, [0, 0, 0, 32 | 4096, 0, 0]), ALLOW);
            assert_eq!(evaluate(&code, mount, [0; 6]), ALLOW);
        }
    }

    #[test]
    fn host_calls_leave_the_rest_of_the_filter_alone() {
        let (schedule, reclaim) = (
            libc::SYS_sched_setscheduler as u32,
            libc::SYS_process_madvise as u32,
        );
        let plain = abi_policy(16, 165, 179);
        let code = with_host_calls(plain.clone());
        assert_eq!(evaluate(&code, reclaim, [3, 0, 1, 21, 0, 0]), NOTIFY);
        for lock in [libc::SYS_mlock, libc::SYS_mlock2, libc::SYS_mlockall] {
            assert_eq!(evaluate(&code, lock as u32, [0; 6]), NOTIFY);
        }
        let option = libc::SYS_setsockopt as u32;
        assert_eq!(evaluate(&code, option, [3, 1, 32, 0, 4, 0]), NOTIFY);
        assert_eq!(evaluate(&code, option, [3, 1, 33, 0, 4, 0]), NOTIFY);
        assert_eq!(evaluate(&code, option, [3, 1, 8, 0, 4, 0]), ALLOW);
        assert_eq!(evaluate(&code, option, [3, 6, 33, 0, 4, 0]), ALLOW);
        let limit = libc::SYS_setrlimit as u32;
        assert_eq!(evaluate(&code, limit, [7, 0, 0, 0, 0, 0]), NOTIFY);
        let (reset, normal) = (libc::SCHED_RESET_ON_FORK as u64, libc::SCHED_OTHER as u64);
        for realtime in [libc::SCHED_FIFO as u64, libc::SCHED_RR as u64] {
            for (thread, policy) in [(0, realtime), (0, realtime | reset), (1234, realtime)] {
                let decision = evaluate(&code, schedule, [thread, policy, 0, 0, 0, 0]);
                assert_eq!(decision, NOTIFY, "{thread} {policy:#x}");
            }
        }
        assert_eq!(
            evaluate(&code, schedule, [1234, normal, 0, 0, 0, 0]),
            NOTIFY
        );
        for policy in [normal, normal | reset, libc::SCHED_BATCH as u64] {
            assert_eq!(evaluate(&code, schedule, [0, policy, 0, 0, 0, 0]), ALLOW);
        }
        for (nr, args) in [
            (16, [0, 0x8004_587d, 0, 0, 0, 0]),
            (16, [0, 0x541b, 0, 0, 0, 0]),
            (165, [0, 0, 0, 32, 0, 0]),
            (165, [0; 6]),
            (179, [0; 6]),
            (431, [0, 7, 0, 0, 0, 0]),
            (443, [0; 6]),
            (1, [0; 6]),
        ] {
            assert_eq!(evaluate(&code, nr, args), evaluate(&plain, nr, args));
        }
        for program in [program(false), program(true)] {
            assert_eq!(program.last().unwrap().k, ENOSYS);
            assert!(program.len() < 256);
        }
    }

    #[test]
    fn kernel_filter_is_inherited_and_keeps_file_io() {
        const CHILD: &str = "DROIDLOOM_TEST_FILESYSTEM_FILTER";
        if std::env::var_os(CHILD).is_some() {
            // Only the test child uses NNP; production installs while privileged.
            assert_eq!(
                unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) },
                0
            );
            install().unwrap();
            let file = tempfile::tempfile().unwrap();
            // Use an invalid FD: even a broken filter cannot touch a filesystem.
            for request in [0x8004587du64, 0xc0045877, 0xc0185879] {
                assert_eq!(unsafe { libc::ioctl(-1, request as libc::c_ulong, 0) }, -1);
                assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
            }
            assert_eq!(unsafe { libc::ioctl(-1, 0x541b, 0) }, -1);
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
            assert_eq!(unsafe { libc::ftruncate(file.as_raw_fd(), 123) }, 0);
            assert!(
                std::process::Command::new("true")
                    .status()
                    .unwrap()
                    .success()
            );
            return;
        }
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "filesystem_guard::tests::kernel_filter_is_inherited_and_keeps_file_io"
                ])
                .env(CHILD, "1")
                .status()
                .unwrap()
                .success()
        );
    }
}
