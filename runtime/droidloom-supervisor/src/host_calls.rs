//! System calls the kernel grants only to the host's root, made for
//! Android's core services in a cell with `isolated_root`.
//!
//! Sound and display threads get realtime priority (`sched_setscheduler`),
//! `system_server` moves the memory of unused apps to swap
//! (`process_madvise`) and keeps the files of the home screen and of `WebView`
//! in memory (`mlock`), init raises limits for a few services (`setrlimit`), and
//! what listens to the kernel's events gets the buffer it asks for
//! (`setsockopt`). `filesystem_guard`'s filter hands these to a small process
//! that starts beside Android's init, in its PID namespace: it reaches no
//! process of the host, and it ends with Android. It makes the call where
//! Android's root or a core service asks with the capability for it. Every
//! other call goes on to the kernel, which decides as ever.
use std::fs;
use std::io::{self, Read};
use std::mem;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};

use droidloom_denial_ipc::SeqPacket;
use droidloom_denial_ipc::identity::{AndroidIds, aid};

use crate::filesystem_guard;

const NAME: &std::ffi::CStr = c"droidloom-calls";

/// Moving an app to swap can take a second; sound does not wait for it.
const THREADS: usize = 3;

/// Android's own maximum, that of its sensor service.
const MAX_REALTIME_PRIORITY: libc::c_int = 10;

/// What Android's ueventd asks for, the most of all.
const MAX_SOCKET_BUFFER: libc::c_int = 16 << 20;

const CAP_SETUID: u32 = 7;
const CAP_NET_ADMIN: u32 = 12;
const CAP_IPC_LOCK: u32 = 14;
const CAP_SYS_PTRACE: u32 = 19;
const CAP_SYS_NICE: u32 = 23;
const CAP_SYS_RESOURCE: u32 = 24;

/// The limits Android's init raises.
const LIMITS: [libc::c_int; 4] = [
    libc::RLIMIT_MEMLOCK as libc::c_int,
    libc::RLIMIT_NICE as libc::c_int,
    libc::RLIMIT_NOFILE as libc::c_int,
    libc::RLIMIT_RTPRIO as libc::c_int,
];

/// Starts the process; its end of the link takes the filter's listener.
///
/// Runs in the cell's PID namespace as the host's root, in a process of one
/// thread, once `/proc` is the cell's.
pub(crate) fn start(ids: AndroidIds) -> io::Result<SeqPacket> {
    let (ours, theirs) = SeqPacket::pair().map_err(io::Error::other)?;
    // Android can mount over /proc; this one stays as it is.
    let proc = open_directory(c"/proc")?;
    // SAFETY: this process has one thread.
    match unsafe { libc::fork() } {
        -1 => Err(io::Error::last_os_error()),
        0 => {
            drop(ours);
            let served = receive_listener(&theirs).and_then(|listener| {
                if let Some(listener) = listener {
                    confine(&[listener.as_raw_fd(), proc.as_raw_fd()])?;
                    serve(&listener, &proc, |caller, needed| {
                        trusted(ids, caller, needed)
                    })?;
                }
                Ok(())
            });
            if let Err(error) = &served {
                eprintln!("droidloom-supervisor: Android's host calls ended: {error}");
            }
            // SAFETY: nothing of the parent's is left to run here.
            unsafe { libc::_exit(served.is_err().into()) }
        }
        _ => Ok(ours),
    }
}

/// Installs the filter on this process, which goes on to be Android's init.
pub(crate) fn install_filter(calls: &SeqPacket) -> io::Result<()> {
    match filesystem_guard::install_with_listener() {
        Ok(listener) => calls
            .send_record(&[0], &[listener.as_fd()])
            .map_err(io::Error::other),
        // An old kernel, or a container manager that listens already.
        Err(error) => {
            eprintln!("droidloom-supervisor: Android makes its own host calls: {error}");
            filesystem_guard::install()
        }
    }
}

fn receive_listener(link: &SeqPacket) -> io::Result<Option<OwnedFd>> {
    match link.receive_record() {
        Ok(mut record) => Ok(record.descriptors.pop()),
        Err(droidloom_denial_ipc::IpcError::PeerClosed) => Ok(None),
        Err(error) => Err(io::Error::other(error)),
    }
}

/// Leaves this process the descriptors in `keep`, its output and the
/// capabilities it works with.
fn confine(keep: &[RawFd]) -> io::Result<()> {
    let mut keep: Vec<libc::c_uint> = keep.iter().map(|fd| *fd as libc::c_uint).collect();
    keep.sort_unstable();
    let mut first = 3;
    for fd in keep.into_iter().chain([libc::c_uint::MAX]) {
        if fd > first {
            // SAFETY: nothing in this process uses the descriptors closed here.
            check(unsafe { libc::syscall(libc::SYS_close_range, first, fd - 1, 0) })?;
        }
        first = fd.saturating_add(1);
    }
    // SAFETY: the name is a NUL-terminated string, the rest are scalars.
    unsafe {
        check(libc::prctl(libc::PR_SET_NAME, NAME.as_ptr()).into())?;
        check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0).into())?;
        check(libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0).into())?;
    }
    let capabilities = [
        CAP_SETUID,
        CAP_NET_ADMIN,
        CAP_SYS_PTRACE,
        CAP_SYS_NICE,
        CAP_SYS_RESOURCE,
    ]
    .into_iter()
    .fold(0, |all, one| all | 1 << one);
    let header: [u32; 2] = [0x2008_0522, 0]; // _LINUX_CAPABILITY_VERSION_3, self
    let data: [u32; 6] = [capabilities, capabilities, 0, 0, 0, 0];
    // SAFETY: both arrays have the layout of version 3.
    check(unsafe { libc::syscall(libc::SYS_capset, header.as_ptr(), data.as_ptr()) })?;
    Ok(())
}

/// Answers the calls until the last process under the filter is gone.
fn serve(
    listener: &OwnedFd,
    proc: &OwnedFd,
    trusted: impl Fn(&Caller, u32) -> bool + Sync,
) -> io::Result<()> {
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..THREADS)
            .map(|_| scope.spawn(|| answer_calls(listener, proc, &trusted)))
            .collect();
        threads
            .into_iter()
            .try_for_each(|thread| thread.join().expect("a call thread does not panic"))
    })
}

fn answer_calls(
    listener: &OwnedFd,
    proc: &OwnedFd,
    trusted: &impl Fn(&Caller, u32) -> bool,
) -> io::Result<()> {
    let sizes = notification_sizes()?;
    let mut request = Buffer::<libc::seccomp_notif>::new(sizes.seccomp_notif);
    let mut response = Buffer::<libc::seccomp_notif_resp>::new(sizes.seccomp_notif_resp);
    loop {
        let mut poll = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized pollfd.
        if unsafe { libc::poll(&raw mut poll, 1, -1) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if poll.revents & libc::POLLIN == 0 {
            return Ok(());
        }
        request.clear();
        // SAFETY: the buffer has the kernel's size of the structure.
        if unsafe {
            libc::ioctl(
                listener.as_raw_fd(),
                libc::SECCOMP_IOCTL_NOTIF_RECV,
                request.as_mut_ptr(),
            )
        } < 0
        {
            match io::Error::last_os_error() {
                // The caller was killed, or another thread was faster.
                error
                    if matches!(
                        error.raw_os_error(),
                        Some(libc::ENOENT | libc::EINTR | libc::EAGAIN)
                    ) =>
                {
                    continue;
                }
                error if error.raw_os_error() == Some(libc::ENOTCONN) => return Ok(()),
                error => return Err(error),
            }
        }
        let request = request.get();
        let answer = make(listener, proc, request, trusted);
        response.clear();
        let reply = response.get_mut();
        reply.id = request.id;
        match answer {
            Some(Ok(value)) => reply.val = value,
            Some(Err(error)) => reply.error = -error.raw_os_error().unwrap_or(libc::EIO),
            None => reply.flags = libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32,
        }
        // It fails when the caller was killed meanwhile.
        // SAFETY: the buffer has the kernel's size of the structure.
        unsafe {
            libc::ioctl(
                listener.as_raw_fd(),
                libc::SECCOMP_IOCTL_NOTIF_SEND,
                response.as_mut_ptr(),
            );
        }
    }
}

/// Makes the call, or leaves it to the kernel (`None`).
fn make(
    listener: &OwnedFd,
    proc: &OwnedFd,
    request: &libc::seccomp_notif,
    trusted: &impl Fn(&Caller, u32) -> bool,
) -> Option<io::Result<i64>> {
    let caller = Caller::read(proc, request.pid).ok()?;
    let number = i64::from(request.data.nr);
    let needed = match number {
        libc::SYS_setrlimit => CAP_SYS_RESOURCE,
        libc::SYS_setsockopt => CAP_NET_ADMIN,
        libc::SYS_mlock | libc::SYS_mlock2 | libc::SYS_mlockall => CAP_IPC_LOCK,
        _ => CAP_SYS_NICE,
    };
    if !trusted(&caller, needed) {
        return None;
    }
    let arguments = &request.data.args;
    let call = match number {
        libc::SYS_setrlimit => {
            let mut limit = [0u64; 2];
            read_memory(request.pid, arguments[1], &mut limit).ok()?;
            Call::Limit {
                resource: int(arguments[0]),
                limit,
            }
        }
        libc::SYS_mlock | libc::SYS_mlock2 | libc::SYS_mlockall => Call::Lock,
        libc::SYS_setsockopt => {
            let mut size = [0];
            if arguments[4] < size_of_val(&size) as u64 {
                return None;
            }
            read_memory(request.pid, arguments[3], &mut size).ok()?;
            Call::Buffer {
                socket: caller.descriptor(int(arguments[0])).ok()?,
                level: int(arguments[1]),
                option: int(arguments[2]),
                size: size[0],
            }
        }
        libc::SYS_sched_setscheduler => {
            let mut priority = [0i32];
            read_memory(request.pid, arguments[2], &mut priority).ok()?;
            Call::Schedule {
                // Thread 0 is the caller.
                thread: match int(arguments[0]) {
                    0 => request.pid.try_into().ok()?,
                    thread => thread,
                },
                policy: int(arguments[1]),
                priority: priority[0],
            }
        }
        libc::SYS_process_madvise => {
            let count = usize::try_from(arguments[2]).ok()?;
            if count > libc::UIO_MAXIOV as usize || arguments[4] != 0 {
                return None;
            }
            let mut ranges = vec![[0usize; 2]; count];
            read_memory(request.pid, arguments[1], &mut ranges).ok()?;
            Call::Reclaim {
                process: caller.descriptor(int(arguments[0])).ok()?,
                ranges,
                advice: int(arguments[3]),
            }
        }
        _ => return None,
    };
    // What was read above is the caller's only if it still waits for this.
    // SAFETY: the request's id is a readable u64.
    if unsafe {
        libc::ioctl(
            listener.as_raw_fd(),
            libc::SECCOMP_IOCTL_NOTIF_ID_VALID,
            &raw const request.id,
        )
    } < 0
    {
        return None;
    }
    call.make(proc, &caller)
}

enum Call {
    Limit {
        resource: libc::c_int,
        limit: [u64; 2],
    },
    /// Of the caller's own memory.
    Lock,
    Buffer {
        socket: OwnedFd,
        level: libc::c_int,
        option: libc::c_int,
        size: libc::c_int,
    },
    Schedule {
        thread: libc::pid_t,
        policy: libc::c_int,
        priority: libc::c_int,
    },
    Reclaim {
        process: OwnedFd,
        ranges: Vec<[usize; 2]>,
        advice: libc::c_int,
    },
}

impl Call {
    fn make(&self, proc: &OwnedFd, caller: &Caller) -> Option<io::Result<i64>> {
        match self {
            Self::Limit { resource, limit } => {
                let realtime = *resource == libc::RLIMIT_RTPRIO as libc::c_int;
                if !LIMITS.contains(resource) || realtime && limit[1] > MAX_REALTIME_PRIORITY as u64
                {
                    return None;
                }
                Some(set_limit(caller.process, *resource, limit))
            }
            Self::Lock => {
                // A process can lock only its own memory. The capability means
                // that no limit applies, so the kernel is told just that.
                let _ = set_limit(
                    caller.process,
                    libc::RLIMIT_MEMLOCK as libc::c_int,
                    &[libc::RLIM_INFINITY; 2],
                );
                None
            }
            Self::Buffer {
                socket,
                level,
                option,
                size,
            } => {
                if *level != libc::SOL_SOCKET
                    || !matches!(*option, libc::SO_RCVBUFFORCE | libc::SO_SNDBUFFORCE)
                    || !(0..=MAX_SOCKET_BUFFER).contains(size)
                {
                    return None;
                }
                // SAFETY: a live descriptor and one int of the given size.
                Some(check(
                    unsafe {
                        libc::setsockopt(
                            socket.as_raw_fd(),
                            *level,
                            *option,
                            (&raw const *size).cast(),
                            size_of_val(size) as libc::socklen_t,
                        )
                    }
                    .into(),
                ))
            }
            Self::Schedule {
                thread,
                policy,
                priority,
            } => {
                if !(0..=MAX_REALTIME_PRIORITY).contains(priority) {
                    return None;
                }
                // SAFETY: the priority is all of the kernel's sched_param.
                Some(check(unsafe {
                    libc::syscall(
                        libc::SYS_sched_setscheduler,
                        *thread,
                        *policy,
                        &raw const *priority,
                    )
                }))
            }
            Self::Reclaim {
                process,
                ranges,
                advice,
            } => {
                if !matches!(*advice, libc::MADV_COLD | libc::MADV_PAGEOUT)
                    || !in_cell(proc, process).ok()?
                {
                    return None;
                }
                // The kernel moves a file's pages only for who may write it.
                // SAFETY: a system call with a scalar argument that changes
                // this thread alone, as the caller's own would.
                unsafe { libc::syscall(libc::SYS_setfsuid, caller.uid) };
                // SAFETY: a range has the layout of iovec; the kernel applies
                // them to the other process, never to this one.
                let result = check(unsafe {
                    libc::syscall(
                        libc::SYS_process_madvise,
                        process.as_raw_fd(),
                        ranges.as_ptr(),
                        ranges.len(),
                        *advice,
                        0,
                    )
                });
                // SAFETY: as above.
                unsafe { libc::syscall(libc::SYS_setfsuid, 0) };
                Some(result)
            }
        }
    }
}

fn set_limit(process: libc::pid_t, resource: libc::c_int, limit: &[u64; 2]) -> io::Result<i64> {
    // SAFETY: the limit has the layout of rlimit64.
    check(unsafe {
        libc::syscall(
            libc::SYS_prlimit64,
            process,
            resource,
            limit.as_ptr(),
            std::ptr::null_mut::<libc::rlimit64>(),
        )
    })
}

/// The thread that asks.
struct Caller {
    process: libc::pid_t,
    uid: u32,
    capabilities: u64,
}

impl Caller {
    fn read(proc: &OwnedFd, thread: u32) -> io::Result<Self> {
        let status = read_proc(proc, &format!("{thread}/status"))?;
        let field = |name: &str, column: usize| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .and_then(|values| values.split_ascii_whitespace().nth(column))
                .ok_or(io::ErrorKind::InvalidData)
        };
        let invalid = |_| io::Error::from(io::ErrorKind::InvalidData);
        Ok(Self {
            process: field("Tgid:", 0)?.parse().map_err(invalid)?,
            uid: field("Uid:", 1)?.parse().map_err(invalid)?,
            capabilities: u64::from_str_radix(field("CapEff:", 0)?, 16).map_err(invalid)?,
        })
    }

    /// A copy of the caller's descriptor `fd`.
    fn descriptor(&self, fd: libc::c_int) -> io::Result<OwnedFd> {
        // SAFETY: both calls take scalars and return a new descriptor.
        unsafe {
            let process = owned(libc::syscall(libc::SYS_pidfd_open, self.process, 0))?;
            owned(libc::syscall(
                libc::SYS_pidfd_getfd,
                process.as_raw_fd(),
                fd,
                0,
            ))
        }
    }
}

/// Android's root and core services, with the capability the call needs.
fn trusted(ids: AndroidIds, caller: &Caller, needed: u32) -> bool {
    // An app can have every capability in a user namespace of its own, but no
    // other user.
    [aid::ROOT, aid::SYSTEM, aid::AUDIOSERVER, aid::CAMERASERVER]
        .into_iter()
        .any(|user| caller.uid == ids.host(user))
        && caller.capabilities & 1 << needed != 0
}

/// Whether a PID descriptor is for a live process of the cell.
fn in_cell(proc: &OwnedFd, process: &OwnedFd) -> io::Result<bool> {
    // The cell's /proc shows 0 for a process of the host, -1 for a dead one.
    let info = read_proc(proc, &format!("self/fdinfo/{}", process.as_raw_fd()))?;
    Ok(info
        .lines()
        .find_map(|line| line.strip_prefix("Pid:"))
        .and_then(|pid| pid.trim().parse::<libc::pid_t>().ok())
        .is_some_and(|pid| pid > 0))
}

fn read_proc(proc: &OwnedFd, path: &str) -> io::Result<String> {
    let path = std::ffi::CString::new(path)?;
    // SAFETY: open_how is plain data; zero is its default.
    let mut how: libc::open_how = unsafe { mem::zeroed() };
    how.flags = (libc::O_RDONLY | libc::O_CLOEXEC) as u64;
    // Past anything Android mounts in there.
    how.resolve = libc::RESOLVE_NO_XDEV | libc::RESOLVE_NO_MAGICLINKS;
    // SAFETY: the path is NUL-terminated and `how` lives for the call.
    let file = unsafe {
        owned(libc::syscall(
            libc::SYS_openat2,
            proc.as_raw_fd(),
            path.as_ptr(),
            &raw const how,
            size_of::<libc::open_how>(),
        ))
    }?;
    let mut text = String::new();
    fs::File::from(file).read_to_string(&mut text)?;
    Ok(text)
}

/// Fills `into` from the memory of the thread `from`.
fn read_memory<T: Copy>(from: u32, address: u64, into: &mut [T]) -> io::Result<()> {
    let length = size_of_val(into);
    if length == 0 {
        return Ok(());
    }
    let local = libc::iovec {
        iov_base: into.as_mut_ptr().cast(),
        iov_len: length,
    };
    let remote = libc::iovec {
        iov_base: address as *mut libc::c_void,
        iov_len: length,
    };
    // SAFETY: `local` is `into`; the integers it holds take any bytes.
    let read = unsafe {
        libc::process_vm_readv(
            from as libc::pid_t,
            &raw const local,
            1,
            &raw const remote,
            1,
            0,
        )
    };
    if usize::try_from(read) == Ok(length) {
        Ok(())
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

fn notification_sizes() -> io::Result<libc::seccomp_notif_sizes> {
    // SAFETY: the structure is plain data the kernel fills.
    unsafe {
        let mut sizes: libc::seccomp_notif_sizes = mem::zeroed();
        check(libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_GET_NOTIF_SIZES,
            0,
            &raw mut sizes,
        ))?;
        Ok(sizes)
    }
}

/// A kernel structure `T` with room for what a newer kernel adds to it.
struct Buffer<T> {
    words: Vec<u64>,
    kind: std::marker::PhantomData<T>,
}

impl<T> Buffer<T> {
    fn new(kernel_size: u16) -> Self {
        let size = usize::from(kernel_size).max(size_of::<T>());
        Self {
            words: vec![0; size.div_ceil(size_of::<u64>())],
            kind: std::marker::PhantomData,
        }
    }

    fn clear(&mut self) {
        self.words.fill(0);
    }

    fn as_mut_ptr(&mut self) -> *mut T {
        self.words.as_mut_ptr().cast()
    }

    fn get(&self) -> &T {
        // SAFETY: the words are large and aligned enough for T, which is
        // plain data in both uses.
        unsafe { &*self.words.as_ptr().cast() }
    }

    fn get_mut(&mut self) -> &mut T {
        // SAFETY: as in `get`.
        unsafe { &mut *self.as_mut_ptr() }
    }
}

fn open_directory(path: &std::ffi::CStr) -> io::Result<OwnedFd> {
    // SAFETY: the path is NUL-terminated.
    unsafe {
        owned(
            libc::open(
                path.as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
            .into(),
        )
    }
}

/// The argument of a system call that is an `int`.
fn int(argument: u64) -> libc::c_int {
    argument as u32 as libc::c_int
}

fn check(result: libc::c_long) -> io::Result<i64> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

/// # Safety
///
/// `result` is that of a call that returns a new descriptor.
unsafe fn owned(result: libc::c_long) -> io::Result<OwnedFd> {
    let fd = check(result)?;
    // SAFETY: a fresh descriptor, owned from here on.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const CHILD: &str = "DROIDLOOM_TEST_HOST_CALLS";

    /// The rest of a test in a process of its own, as the filter stays.
    fn in_child(name: &str) -> bool {
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let test = format!("host_calls::tests::{name}");
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        false
    }

    fn scheduler(thread: libc::pid_t) -> libc::c_long {
        // SAFETY: a system call with a scalar argument.
        unsafe { libc::syscall(libc::SYS_sched_getscheduler, thread) }
    }

    fn schedule(
        thread: libc::pid_t,
        policy: libc::c_int,
        priority: libc::c_int,
    ) -> io::Result<i64> {
        // SAFETY: the priority is all of the kernel's sched_param.
        check(unsafe {
            libc::syscall(
                libc::SYS_sched_setscheduler,
                thread,
                policy,
                &raw const priority,
            )
        })
    }

    /// As bionic does: glibc would make another call.
    fn limit(resource: libc::__rlimit_resource_t, value: u64) -> io::Result<i64> {
        let limit = [value; 2];
        // SAFETY: the limit has the layout of rlimit64.
        check(unsafe { libc::syscall(libc::SYS_setrlimit, resource, limit.as_ptr()) })
    }

    /// The filter on this thread alone, answered by another one of `trusted`.
    fn under_filter(trusted: impl Fn(&Caller, u32) -> bool + Sync, calls: impl FnOnce() + Send) {
        let proc = open_directory(c"/proc").unwrap();
        std::thread::scope(|scope| {
            let (send, receive) = std::sync::mpsc::channel::<OwnedFd>();
            scope.spawn(move || {
                // SAFETY: scalar arguments. Without root a filter needs this.
                assert_eq!(
                    unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) },
                    0
                );
                send.send(filesystem_guard::install_with_listener().unwrap())
                    .unwrap();
                calls();
            });
            let listener = receive.recv().unwrap();
            // It returns once the filtered thread is gone.
            serve(&listener, &proc, &trusted).unwrap();
        });
    }

    #[test]
    fn calls_are_made_for_a_trusted_caller() {
        if !in_child("calls_are_made_for_a_trusted_caller") {
            return;
        }
        let mut other = Command::new("sleep").arg("20").spawn().unwrap();
        let thread = other.id() as libc::pid_t;
        under_filter(
            |_, _| true,
            || {
                schedule(thread, libc::SCHED_BATCH, 0).unwrap();
                assert_eq!(scheduler(thread), i64::from(libc::SCHED_BATCH));
                // The answer is the kernel's.
                let error = schedule(thread, libc::SCHED_BATCH, 5).unwrap_err();
                assert_eq!(error.raw_os_error(), Some(libc::EINVAL));
                let error = schedule(libc::pid_t::MAX, libc::SCHED_BATCH, 0).unwrap_err();
                assert_eq!(error.raw_os_error(), Some(libc::ESRCH));
                limit(libc::RLIMIT_NOFILE, 200).unwrap();
                // The test has no right to the answer, which is the kernel's.
                let socket = std::os::unix::net::UnixDatagram::unbound().unwrap();
                let force = |option, size: libc::c_int| {
                    // SAFETY: a live descriptor and one int of the given size.
                    check(
                        unsafe {
                            libc::setsockopt(
                                socket.as_raw_fd(),
                                libc::SOL_SOCKET,
                                option,
                                (&raw const size).cast(),
                                4,
                            )
                        }
                        .into(),
                    )
                };
                force(libc::SO_RCVBUF, 4096).unwrap();
                let error = force(libc::SO_RCVBUFFORCE, 4096).unwrap_err();
                assert_eq!(error.raw_os_error(), Some(libc::EPERM));
                // Nor to more locked memory than its limit.
                limit(libc::RLIMIT_MEMLOCK, 0).unwrap();
                let page = [0u8; 1];
                for call in [libc::SYS_mlock, libc::SYS_mlock2] {
                    // SAFETY: the range is this thread's own byte.
                    let locked =
                        check(unsafe { libc::syscall(call, page.as_ptr(), page.len(), 0) });
                    assert_eq!(locked.unwrap_err().raw_os_error(), Some(libc::EPERM));
                }
                // This one is not for the helper; the kernel lets anyone lower it.
                limit(libc::RLIMIT_CORE, 0).unwrap();
            },
        );
        other.kill().unwrap();
        other.wait().unwrap();
    }

    #[test]
    fn other_calls_are_the_kernels() {
        if !in_child("other_calls_are_the_kernels") {
            return;
        }
        let mut other = Command::new("sleep").arg("20").spawn().unwrap();
        let thread = other.id() as libc::pid_t;
        under_filter(
            |caller, needed| trusted(AndroidIds::HOST, caller, needed),
            || {
                schedule(0, libc::SCHED_BATCH, 0).unwrap();
                schedule(thread, libc::SCHED_BATCH, 0).unwrap();
                assert_eq!(scheduler(thread), i64::from(libc::SCHED_BATCH));
                // Init belongs to root.
                let error = schedule(1, libc::SCHED_BATCH, 0).unwrap_err();
                assert_eq!(error.raw_os_error(), Some(libc::EPERM));
                // SAFETY: no such descriptor, and no range is read.
                let result = check(unsafe {
                    libc::syscall(
                        libc::SYS_process_madvise,
                        -1,
                        std::ptr::null::<libc::iovec>(),
                        0,
                        libc::MADV_COLD,
                        0,
                    )
                });
                assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EBADF));
            },
        );
        other.kill().unwrap();
        other.wait().unwrap();
    }

    #[test]
    fn only_androids_core_users_are_trusted() {
        let caller = |uid, capabilities| Caller {
            process: 1,
            uid,
            capabilities,
        };
        let nice = 1 << CAP_SYS_NICE;
        for ids in [AndroidIds::HOST, AndroidIds::ISOLATED] {
            let trusted = |user, capabilities| {
                trusted(ids, &caller(ids.host(user), capabilities), CAP_SYS_NICE)
            };
            for user in [aid::ROOT, aid::SYSTEM, aid::AUDIOSERVER] {
                assert!(trusted(user, nice), "{user}");
                assert!(!trusted(user, !nice), "{user}");
            }
            // adb's shell and an app.
            for user in [2000, 10_123, 1_010_123] {
                assert!(!trusted(user, u64::MAX), "{user}");
            }
        }
        // The host's own users are nobody in a cell with numbers of its own.
        let host = caller(1000, u64::MAX);
        assert!(!trusted(AndroidIds::ISOLATED, &host, CAP_SYS_NICE));
        // Each call takes its own capability.
        assert!(!trusted(
            AndroidIds::HOST,
            &caller(0, nice),
            CAP_SYS_RESOURCE
        ));
    }

    #[test]
    fn callers_and_their_descriptors_are_read_past_mounts() {
        let proc = open_directory(c"/proc").unwrap();
        let own = Caller::read(&proc, std::process::id()).unwrap();
        assert_eq!(own.process, std::process::id() as libc::pid_t);
        // SAFETY: a credential query without side effects.
        assert_eq!(own.uid, unsafe { libc::geteuid() });
        // SAFETY: scalars in, a new descriptor out.
        let descriptor = unsafe { owned(libc::syscall(libc::SYS_pidfd_open, own.process, 0)) };
        assert!(in_cell(&proc, &descriptor.unwrap()).unwrap());
        // Another file system below /proc, as Android could mount one.
        assert!(read_proc(&proc, "sys/fs/binfmt_misc/status").is_err());
    }
}
