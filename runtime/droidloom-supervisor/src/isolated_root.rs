//! A cell whose root is an ordinary user of the host.
//!
//! Android's users get numbers of their own on the host
//! ([`AndroidIds::ISOLATED`]) through a user namespace, which owns every other
//! namespace of the cell: Android's root rules in there and is nobody outside.
//!
//! The namespace starts with the network, which the host sets up from outside.
//! Three processes start the cell in it:
//!
//! - the *outer* one is what droidloomd started. It stays root of the host,
//!   does no more than wait, and ends with Android;
//! - *init*, its child, is process 1 of the cell and root in there only. It
//!   waits for the cell's files, takes a mount namespace of its own from them
//!   and becomes Android's init;
//! - the *builder* is root of the host in the cell's PID namespace. It mounts
//!   what only that root may, as for any cell, and is gone before Android
//!   starts.
//!
//! Android's storage and images keep the owners they have on the disk, so a
//! cell can go back and forth: idmapped mounts give them their numbers.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Child;

use droidloom_denial_ipc::SeqPacket;
use droidloom_denial_ipc::identity::AndroidIds;

/// `NS_GET_USERNS` in linux/nsfs.h.
const NS_GET_USERNS: libc::c_ulong = 0xb701;

/// Where Android finds its two BPF file systems. The second one is for
/// netbpfload alone, which takes its permission from there and unmounts it.
const BPF_MOUNTS: [&CStr; 2] = [c"/sys/fs/bpf", c"/dev/droidloom/bpf"];

/// Android's init labels its property files, which takes a file system that
/// the cell's own root mounted.
const PROPERTIES: &CStr = c"/dev/__properties__";

/// The directories that init mounts these on.
pub(crate) fn mount_points() -> impl Iterator<Item = &'static Path> {
    BPF_MOUNTS
        .into_iter()
        .chain([PROPERTIES])
        .map(|path| Path::new(OsStr::from_bytes(path.to_bytes())))
}

/// What the kernel lets the cell load through the second one: the types of
/// Android's network programs and maps, whose bits are `enum bpf_prog_type`
/// and `enum bpf_map_type` in linux/bpf.h. Tracing programs could read the
/// kernel's memory and are not among them.
const BPF_DELEGATION: [(&CStr, &CStr); 5] = [
    (c"delegate_cmds", c"map_create:prog_load:btf_load"),
    (c"delegate_maps", c"0xb000a46"),
    (c"delegate_progs", c"0x8204231a"),
    (
        c"delegate_attachs",
        c"cgroup_inet_ingress:cgroup_inet_egress:cgroup_inet_sock_create:cgroup_inet_sock_release:cgroup_inet4_bind:cgroup_inet6_bind:cgroup_inet4_connect:cgroup_inet6_connect",
    ),
    (
        c"delegate_attachs",
        c"cgroup_udp4_recvmsg:cgroup_udp6_recvmsg:cgroup_udp4_sendmsg:cgroup_udp6_sendmsg:cgroup_getsockopt:cgroup_setsockopt:cgroup_sock_ops",
    ),
];

/// File systems whose files belong to whoever mounted them; the kernel gives
/// their owners no other numbers.
const WITHOUT_OWNERS: [&str; 8] = [
    "proc", "sysfs", "cgroup", "cgroup2", "devpts", "binder", "bpf", "devtmpfs",
];

fn context(what: &str, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{what}: {error}"))
}

fn check(result: libc::c_long) -> io::Result<libc::c_long> {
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
    Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
}

fn ipc(error: droidloom_denial_ipc::IpcError) -> io::Error {
    io::Error::other(error)
}

/// Sets both limits of `resource`; the host's root may raise any.
fn allow(resource: libc::__rlimit_resource_t, value: libc::rlim_t) -> io::Result<()> {
    let limit = libc::rlimit {
        rlim_cur: value,
        rlim_max: value,
    };
    // SAFETY: the kernel reads one initialized structure.
    check(unsafe { libc::setrlimit(resource, &raw const limit) }.into()).map(drop)
}

/// A process that holds the cell's new user and network namespaces until they
/// have a name.
pub(crate) struct Holder(Child);

impl Holder {
    pub(crate) fn start(ids: AndroidIds) -> io::Result<Self> {
        let mut command = droidloom_cpu_placement::command("sleep");
        command.arg("infinity");
        // SAFETY: the child calls only async-signal-safe functions, on
        // scalars and one structure on its stack.
        unsafe {
            command.pre_exec(|| {
                // The whole cell shares what its creator may lock or queue.
                for resource in [
                    libc::RLIMIT_MEMLOCK,
                    libc::RLIMIT_SIGPENDING,
                    libc::RLIMIT_MSGQUEUE,
                ] {
                    allow(resource, libc::RLIM_INFINITY)?;
                }
                check(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL).into())?;
                check(libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET).into())?;
                Ok(())
            });
        }
        // spawn() returns once the child has executed sleep.
        let holder = Self(command.spawn()?);
        for name in ["uid_map", "gid_map"] {
            fs::write(format!("/proc/{}/{name}", holder.pid()), ids.map())?;
        }
        Ok(holder)
    }

    pub(crate) fn pid(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Lets Android's root make groups below the one droidloomd is in, which is
/// the root of the cell's hierarchy.
pub(crate) fn delegate_cgroup(ids: AndroidIds) -> io::Result<()> {
    let membership = fs::read_to_string("/proc/self/cgroup")?;
    let Some(own) = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))
    else {
        return Err(io::Error::other("the host has no cgroup v2 hierarchy"));
    };
    crate::cpu_placement::give_group(&Path::new("/sys/fs/cgroup").join(own), ids)
}

/// The cell's user namespace: the one its network belongs to, in which this
/// process already is.
fn user_namespace() -> io::Result<OwnedFd> {
    let network = File::open("/proc/self/ns/net")?;
    // SAFETY: the request takes no argument and returns a new descriptor.
    let users = unsafe { owned(libc::ioctl(network.as_raw_fd(), NS_GET_USERNS as _).into()) }?;
    // SAFETY: zero is a valid stat, which the kernel fills.
    let (mut theirs, mut ours): (libc::stat, libc::stat) = unsafe { std::mem::zeroed() };
    // SAFETY: a live descriptor, a NUL-terminated path and two structures.
    unsafe {
        check(libc::fstat(users.as_raw_fd(), &raw mut theirs).into())?;
        check(libc::stat(c"/proc/self/ns/user".as_ptr(), &raw mut ours).into())?;
    }
    if (theirs.st_dev, theirs.st_ino) == (ours.st_dev, ours.st_ino) {
        return Err(io::Error::other(
            "the cell's network belongs to the host's root",
        ));
    }
    Ok(users)
}

/// Init's side of the start.
pub(crate) struct Inside(SeqPacket);

impl Inside {
    /// Waits for the cell's files, then leaves this process in namespaces that
    /// are the cell's own. Returns the link to the process that makes
    /// Android's host calls.
    pub(crate) fn settle(self) -> io::Result<SeqPacket> {
        let mut ready = self.0.receive_record().map_err(ipc)?;
        let calls = ready
            .descriptors
            .pop()
            .ok_or_else(|| io::Error::other("the cell has no helper for host calls"))?;
        // SAFETY: a system call with a scalar argument; one thread runs.
        check(unsafe { libc::unshare(libc::CLONE_NEWNS | libc::CLONE_NEWCGROUP) }.into())?;
        std::env::set_current_dir("/")?;
        for (context, target) in ready.descriptors.iter().zip(BPF_MOUNTS) {
            let flags = libc::MOUNT_ATTR_NOSUID | libc::MOUNT_ATTR_NODEV | libc::MOUNT_ATTR_NOEXEC;
            // SAFETY: scalars and a live descriptor; a new one comes back.
            let mount = unsafe {
                owned(libc::syscall(
                    libc::SYS_fsmount,
                    context.as_raw_fd(),
                    libc::FSMOUNT_CLOEXEC,
                    flags,
                ))
            }?;
            attach(&mount, target)?;
        }
        mount(
            c"tmpfs",
            PROPERTIES,
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            c"mode=0711",
        )?;
        SeqPacket::from_owned_fd(calls).map_err(ipc)
    }
}

/// The builder's side of the start.
pub(crate) struct Outside {
    link: SeqPacket,
    users: OwnedFd,
    bpf: Vec<OwnedFd>,
}

impl Outside {
    /// Gives every mount below `root` Android's owners. The kernel does that
    /// only to a mount that is nowhere to be seen, one at a time: the tree is
    /// made again from copies, and covers `root`. After this the host's root,
    /// which is nobody in there, makes no more files below `root`.
    pub(crate) fn give_owners(&self, root: &Path) -> io::Result<()> {
        let mut copies = Vec::new();
        for mount in mounts_below(&fs::read_to_string("/proc/self/mountinfo")?, root) {
            let copied = self.copy_with_owners(&mount);
            let name = mount.path.display();
            if let Some(copy) = copied.map_err(|error| context(&format!("own {name}"), &error))? {
                copies.push((mount.path, copy));
            }
        }
        for (path, copy) in copies {
            attach(&copy, &CString::new(path.as_os_str().as_bytes())?)
                .map_err(|error| context(&format!("place {}", path.display()), &error))?;
        }
        Ok(())
    }

    /// `None` for a mount that another one covers.
    fn copy_with_owners(&self, mount: &Mount) -> io::Result<Option<OwnedFd>> {
        let path = CString::new(mount.path.as_os_str().as_bytes())?;
        // SAFETY: zero is a valid statx, which the kernel fills.
        let mut found: libc::statx = unsafe { std::mem::zeroed() };
        // SAFETY: a NUL-terminated path and one structure.
        check(
            unsafe {
                libc::statx(
                    libc::AT_FDCWD,
                    path.as_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT,
                    libc::STATX_TYPE,
                    &raw mut found,
                )
            }
            .into(),
        )?;
        if found.stx_attributes & libc::STATX_ATTR_MOUNT_ROOT as u64 == 0 {
            return Ok(None);
        }
        let copy = copy_of(&path)?;
        // A host service checks who connects to its socket, by the number the
        // host knows them by.
        let socket = u32::from(found.stx_mode) & libc::S_IFMT == libc::S_IFSOCK;
        if !socket && !WITHOUT_OWNERS.contains(&mount.filesystem.as_str()) {
            match give_owner(&self.users, &copy) {
                // Everybody may read a package's files, whoever owns them.
                Err(error) if error.kind() == io::ErrorKind::Unsupported && mount.read_only => {}
                result => result?,
            }
        }
        Ok(Some(copy))
    }

    /// The cell is complete, with `calls` to its helper: init can go on.
    pub(crate) fn finish(&self, calls: &SeqPacket) -> io::Result<()> {
        let [own, network] = self.bpf.as_slice() else {
            return Err(io::Error::other("the cell has no BPF file systems"));
        };
        delegate(network)?;
        for context in [own, network] {
            configure(context, libc::FSCONFIG_CMD_CREATE, None)?;
        }
        self.link
            .send_record(&[0], &[own.as_fd(), network.as_fd(), calls.as_fd()])
            .map_err(ipc)
    }
}

/// Lets the cell load Android's network programs through this BPF file system.
fn delegate(network: &OwnedFd) -> io::Result<()> {
    for (key, value) in BPF_DELEGATION {
        configure(network, libc::FSCONFIG_SET_STRING, Some((key, value))).map_err(|error| {
            context(
                "isolating Android needs Linux 6.9 or newer for its network",
                &error,
            )
        })?;
    }
    Ok(())
}

fn configure(
    context: &OwnedFd,
    command: libc::c_uint,
    option: Option<(&CStr, &CStr)>,
) -> io::Result<()> {
    let pointer = |text: Option<&CStr>| text.map_or(std::ptr::null(), CStr::as_ptr);
    // SAFETY: a live descriptor; the strings are NUL-terminated or absent.
    check(unsafe {
        libc::syscall(
            libc::SYS_fsconfig,
            context.as_raw_fd(),
            command,
            pointer(option.map(|(key, _)| key)),
            pointer(option.map(|(_, value)| value)),
            0,
        )
    })
    .map(drop)
}

fn attach(mount: &OwnedFd, target: &CStr) -> io::Result<()> {
    // SAFETY: a live descriptor and two NUL-terminated paths.
    check(unsafe {
        libc::syscall(
            libc::SYS_move_mount,
            mount.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::MOVE_MOUNT_F_EMPTY_PATH,
        )
    })
    .map(drop)
}

/// A copy of the mount at `path`, attached nowhere.
fn copy_of(path: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: a NUL-terminated path and scalars; a new descriptor.
    unsafe {
        owned(libc::syscall(
            libc::SYS_open_tree,
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC,
        ))
    }
}

/// Gives the files of `copy` the owners that `users` maps theirs to.
fn give_owner(users: &impl AsRawFd, copy: &OwnedFd) -> io::Result<()> {
    let attributes = libc::mount_attr {
        attr_set: libc::MOUNT_ATTR_IDMAP,
        attr_clr: 0,
        propagation: 0,
        userns_fd: users.as_raw_fd() as u64,
    };
    // SAFETY: a live descriptor, a NUL-terminated path, and one structure of
    // this size, which the kernel reads.
    let result = check(unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            copy.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            &raw const attributes,
            size_of::<libc::mount_attr>(),
        )
    });
    match result {
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "isolating Android needs a file system with idmapped mounts, and this one has none on this kernel",
        )),
        result => result.map(drop),
    }
}

/// Whether this host can isolate Android with its storage in `data`: the error
/// says what is missing. Changes nothing.
///
/// Takes the host's root and a process of one thread.
///
/// # Errors
///
/// When the kernel, or the file system of `data`, lacks something it takes.
pub fn check_host(data: &Path) -> io::Result<()> {
    let holder = Holder::start(AndroidIds::ISOLATED)
        .map_err(|error| context("isolating Android needs user namespaces", &error))?;
    let users = OwnedFd::from(File::open(format!("/proc/{}/ns/user", holder.pid()))?);
    let copy = copy_of(&CString::new(data.as_os_str().as_bytes())?)?;
    give_owner(&users, &copy).map_err(|error| context(&data.display().to_string(), &error))?;
    let (told, tells) = SeqPacket::pair().map_err(ipc)?;
    let inside = in_child(move || {
        become_root_of(&users)?;
        // SAFETY: a system call with a scalar argument; one thread runs.
        check(unsafe { libc::unshare(libc::CLONE_NEWNS) }.into())?;
        tells
            .send_record(&[0], &[begin_bpf()?.as_fd()])
            .map_err(ipc)
    })?;
    if wait(inside)? != 0 {
        return Err(io::Error::other(
            "this host does not let Android have a root of its own",
        ));
    }
    let mut record = told.receive_record().map_err(ipc)?;
    let network = record.descriptors.pop();
    delegate(&network.ok_or_else(|| io::Error::other("no BPF file system"))?)
}

/// A mount at or below the cell's root.
#[derive(Debug, Eq, PartialEq)]
struct Mount {
    path: PathBuf,
    filesystem: String,
    read_only: bool,
}

/// One for each place, the last where several are stacked, and none before the
/// one it is in.
fn mounts_below(mountinfo: &str, root: &Path) -> Vec<Mount> {
    let mounts: BTreeMap<PathBuf, Mount> = mountinfo
        .lines()
        .filter_map(|line| {
            let (mount, filesystem) = line.split_once(" - ")?;
            let fields: Vec<&str> = mount.split(' ').collect();
            let path = PathBuf::from(unescape(fields.get(4)?));
            let mount = Mount {
                path: path.clone(),
                filesystem: filesystem.split(' ').next()?.to_owned(),
                read_only: fields[5].split(',').any(|option| option == "ro"),
            };
            path.starts_with(root).then_some((path, mount))
        })
        .collect();
    mounts.into_values().collect()
}

/// A path as mountinfo writes it, with `\040` for a space.
fn unescape(text: &str) -> std::ffi::OsString {
    let bytes = text.as_bytes();
    let mut path = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let code = (bytes[at] == b'\\')
            .then(|| text.get(at + 1..at + 4))
            .flatten()
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        path.push(code.unwrap_or(bytes[at]));
        at += if code.is_some() { 4 } else { 1 };
    }
    std::os::unix::ffi::OsStringExt::from_vec(path)
}

/// Starts init and the builder, and waits for Android's end.
///
/// `build` makes the cell and `start` turns init into Android's; each runs in
/// its own process, and `start` returns only when it fails. This process must
/// have one thread, the cell's network and a mount namespace of its own. It
/// returns when the cell could not start, and exits as Android's init does.
pub(crate) fn run(
    build: impl FnOnce(&Outside) -> io::Result<()>,
    start: impl FnOnce(Inside) -> io::Result<()>,
) -> io::Error {
    match run_cell(build, start) {
        Ok(code) => std::process::exit(code),
        Err(error) => error,
    }
}

fn run_cell(
    build: impl FnOnce(&Outside) -> io::Result<()>,
    start: impl FnOnce(Inside) -> io::Result<()>,
) -> io::Result<i32> {
    let users = user_namespace()?;
    let (outside, inside) = SeqPacket::pair().map_err(ipc)?;
    let (init, bpf) = start_init(&users, move || start(Inside(inside)))?;
    let complete = File::open(format!("/proc/{init}/ns/pid"))
        .and_then(|namespace| {
            // SAFETY: a live descriptor and a scalar.
            check(unsafe { libc::setns(namespace.as_raw_fd(), libc::CLONE_NEWPID) }.into())
        })
        .and_then(|_| {
            in_child(move || {
                end_with_parent()?;
                // It shows the cell's processes to the builder from here on.
                let flags = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
                mount(c"proc", c"/proc", flags, c"")?;
                build(&Outside {
                    link: outside,
                    users,
                    bpf,
                })
            })
        })
        .and_then(wait)
        .and_then(|code| match code {
            0 => Ok(()),
            _ => Err(io::Error::other("the cell was not built")),
        });
    if complete.is_err() {
        // SAFETY: scalars; `init` is this process's child, not yet reaped.
        unsafe { libc::kill(init, libc::SIGKILL) };
    }
    let code = wait(init)?;
    complete.map(|()| code)
}

/// Runs `work` in a child process, whose status is zero when it succeeds.
fn in_child(work: impl FnOnce() -> io::Result<()>) -> io::Result<libc::pid_t> {
    // SAFETY: this process has one thread.
    match unsafe { libc::fork() } {
        -1 => Err(io::Error::last_os_error()),
        0 => end(&work()),
        child => Ok(child),
    }
}

fn end(result: &io::Result<()>) -> ! {
    if let Err(error) = result {
        eprintln!("droidloom-supervisor: {error}");
    }
    // SAFETY: nothing of the parent's is left to run in this process.
    unsafe { libc::_exit(result.is_err().into()) }
}

/// The kernel kills this process when the one that started it ends.
pub(crate) fn end_with_parent() -> io::Result<()> {
    // SAFETY: scalar arguments.
    check(unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) }.into()).map(drop)
}

/// The exit code of `child`, with a signal's as shells write it.
fn wait(child: libc::pid_t) -> io::Result<i32> {
    let mut status = 0;
    loop {
        // SAFETY: the kernel writes one integer.
        match check(unsafe { libc::waitpid(child, &raw mut status, 0) }.into()) {
            Ok(_) if libc::WIFEXITED(status) => return Ok(libc::WEXITSTATUS(status)),
            Ok(_) => return Ok(128 + libc::WTERMSIG(status)),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Mounts a new file system of `kind` at `target`.
fn mount(kind: &CStr, target: &CStr, flags: libc::c_ulong, options: &CStr) -> io::Result<()> {
    // SAFETY: NUL-terminated strings and scalars.
    check(
        unsafe {
            libc::mount(
                kind.as_ptr(),
                target.as_ptr(),
                kind.as_ptr(),
                flags,
                options.as_ptr().cast(),
            )
        }
        .into(),
    )
    .map(drop)
}

/// Starts process 1 of new namespaces that belong to `users`, as the root in
/// there. It is this process's own child: a passing one makes the namespaces.
/// That one also begins the BPF file systems, which must belong to `users` but
/// take the host's root to finish.
fn start_init(
    users: &OwnedFd,
    run: impl FnOnce() -> io::Result<()>,
) -> io::Result<(libc::pid_t, Vec<OwnedFd>)> {
    let (told, tells) = SeqPacket::pair().map_err(ipc)?;
    let passing = in_child(move || {
        become_root_of(users)?;
        let others = libc::CLONE_NEWPID | libc::CLONE_NEWIPC | libc::CLONE_NEWUTS;
        // SAFETY: a system call with a scalar argument; one thread runs.
        check(unsafe { libc::unshare(others) }.into())?;
        // SAFETY: as a fork, on this process's own stack.
        let init = check(unsafe {
            libc::syscall(
                libc::SYS_clone,
                libc::CLONE_PARENT | libc::SIGCHLD,
                0,
                0,
                0,
                0,
            )
        })?;
        if init == 0 {
            // The credentials are settled, so this stays.
            end(&end_with_parent().and_then(|()| run()));
        }
        // Only the owner of a mount namespace may begin a file system.
        // SAFETY: a system call with a scalar argument; one thread runs.
        check(unsafe { libc::unshare(libc::CLONE_NEWNS) }.into())?;
        let bpf = [begin_bpf()?, begin_bpf()?];
        tells
            .send_record(&init.to_ne_bytes(), &[bpf[0].as_fd(), bpf[1].as_fd()])
            .map_err(ipc)
    })?;
    if wait(passing)? != 0 {
        return Err(io::Error::other("the cell's namespaces were not made"));
    }
    let record = told.receive_record().map_err(ipc)?;
    <[u8; size_of::<libc::c_long>()]>::try_from(record.bytes)
        .ok()
        .and_then(|bytes| libc::pid_t::try_from(libc::c_long::from_ne_bytes(bytes)).ok())
        .map(|init| (init, record.descriptors))
        .ok_or_else(|| io::Error::other("the cell's init has no process ID"))
}

fn begin_bpf() -> io::Result<OwnedFd> {
    // SAFETY: a NUL-terminated name and a scalar; a new descriptor.
    unsafe {
        owned(libc::syscall(
            libc::SYS_fsopen,
            c"bpf".as_ptr(),
            libc::FSOPEN_CLOEXEC,
        ))
    }
}

/// Every capability in `users`, none on the host.
fn become_root_of(users: &OwnedFd) -> io::Result<()> {
    // SAFETY: scalars and a live descriptor; one thread runs. The raw calls
    // change this thread, all of the process.
    unsafe {
        check(libc::setns(users.as_raw_fd(), libc::CLONE_NEWUSER).into())?;
        check(libc::syscall(
            libc::SYS_setgroups,
            0,
            std::ptr::null::<libc::gid_t>(),
        ))?;
        check(libc::syscall(libc::SYS_setresgid, 0, 0, 0))?;
        check(libc::syscall(libc::SYS_setresuid, 0, 0, 0))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_mount_of_each_place_comes_after_the_one_it_is_in() {
        let mountinfo = "\
20 1 8:1 / / rw - ext4 /dev/sda1 rw
31 30 7:1 /system /run/cell/root/system ro,nosuid - erofs /dev/loop1 ro
32 31 8:1 /usr/lib/a.rc /run/cell/root/system/a.rc ro - ext4 /dev/sda1 rw
33 31 0:31 /b.rc /run/cell/root/system/a.rc rw - tmpfs tmpfs rw
30 20 0:30 / /run/cell/root rw,nosuid shared:3 - tmpfs tmpfs rw
34 30 0:32 / /run/cell/root/proc rw - proc proc rw
36 30 8:1 /var/data /run/cell/root/data/a\\040b rw - ext4 /dev/sda1 rw
37 20 0:33 / /run/cell/rootless rw - tmpfs tmpfs rw
";
        let expected = [
            ("", "tmpfs", false),
            ("/data/a b", "ext4", false),
            ("/proc", "proc", false),
            ("/system", "erofs", true),
            ("/system/a.rc", "tmpfs", false),
        ];
        assert_eq!(
            mounts_below(mountinfo, Path::new("/run/cell/root")),
            expected.map(|(path, filesystem, read_only)| Mount {
                path: format!("/run/cell/root{path}").into(),
                filesystem: filesystem.to_owned(),
                read_only,
            })
        );
    }

    #[test]
    fn no_program_that_reads_the_kernels_memory_is_delegated() {
        let programs = BPF_DELEGATION
            .iter()
            .find(|(key, _)| *key == c"delegate_progs")
            .unwrap()
            .1;
        let programs = programs.to_str().unwrap().strip_prefix("0x").unwrap();
        let programs = u64::from_str_radix(programs, 16).unwrap();
        // KPROBE, TRACEPOINT, PERF_EVENT, RAW_TRACEPOINT,
        // RAW_TRACEPOINT_WRITABLE, TRACING, STRUCT_OPS, EXT and LSM.
        for tracing in [2, 5, 7, 17, 24, 26, 27, 28, 29] {
            assert_eq!(programs >> tracing & 1, 0, "{tracing}");
        }
    }
}
