//! The threads that make a game's frames, for Denial to count.
//!
//! While a task's window is a game to Denial (frame timeline v4
//! `content_threads`), Denial floors each thread that makes its frames to
//! the clock those frames need, from the cycles the thread spends on each.
//! An Android app's threads run as the app's own user, so droidloomd names
//! the package's busy threads and opens their cycle counters
//! (`content_counters`); this module asks it once a second and hands new
//! counters to the main thread, which passes them to Denial
//! (`add_content_thread`). The floors and ceilings Denial sends back
//! (`thread_floor`) go to droidloomd (`thread_floors`), which gives them. Requests leave from
//! one worker thread, so a busy daemon never holds a frame.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

const CONTROL_SOCKET: &str = "/run/droidloom/control.sock";
const TIMEOUT: Duration = Duration::from_secs(2);
/// How often droidloomd is asked which threads are busy.
const POLL: Duration = Duration::from_secs(1);
const MAX_RESPONSE: u64 = 64 * 1024;
/// Descriptors one response may carry: 16 threads, three kinds of core.
const MAX_DESCRIPTORS: usize = 48;

enum Job {
    Want(String),
    Stop(String),
    Floors(String, Vec<(u32, (u32, u32))>),
}

/// Counters of a package's threads for Denial, and threads to take back.
pub(super) struct Handover {
    pub package: String,
    pub added: Vec<(u32, Vec<OwnedFd>)>,
    pub removed: Vec<u32>,
}

pub(super) struct ContentThreads {
    jobs: Option<mpsc::Sender<Job>>,
    handovers: mpsc::Receiver<Handover>,
}

impl ContentThreads {
    pub fn new() -> Self {
        let (jobs, receiver) = mpsc::channel();
        let (sender, handovers) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("droidloom-content-threads".into())
            .spawn(move || run(&receiver, &sender));
        if let Err(error) = &worker {
            eprintln!("Droidloom content threads unavailable: {error}");
        }
        Self {
            jobs: worker.ok().map(|_| jobs),
            handovers,
        }
    }

    fn send(&self, job: Job) {
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(job);
        }
    }

    /// Denial wants `package`'s threads, or no longer does.
    pub fn want(&self, package: &str, wanted: bool) {
        self.send(if wanted {
            Job::Want(package.to_owned())
        } else {
            Job::Stop(package.to_owned())
        });
    }

    /// Denial asks `utilization` and `ceiling` for `package`'s thread `tid`.
    pub fn floor(&self, package: &str, tid: u32, utilization: u32, ceiling: u32) {
        self.send(Job::Floors(
            package.to_owned(),
            vec![(tid, (utilization, ceiling))],
        ));
    }

    /// Counters ready for Denial.
    pub fn handovers(&self) -> impl Iterator<Item = Handover> + '_ {
        self.handovers.try_iter()
    }
}

struct Wanted {
    package: String,
    /// Threads whose counters went to Denial.
    known: BTreeSet<u32>,
    next_poll: Instant,
}

fn run(jobs: &mpsc::Receiver<Job>, handovers: &mpsc::Sender<Handover>) {
    let mut wanted: Option<Wanted> = None;
    loop {
        let job = match &wanted {
            Some(wanted) => {
                jobs.recv_timeout(wanted.next_poll.saturating_duration_since(Instant::now()))
            }
            None => jobs.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let mut floors: BTreeMap<String, BTreeMap<u32, (u32, u32)>> = BTreeMap::new();
        let mut next = match job {
            Ok(job) => Some(job),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        while let Some(job) = next {
            match job {
                // A new window starts over, even of the same package: its
                // surface has none of the counters handed out before.
                Job::Want(package) => {
                    if let Some(previous) =
                        wanted.take().filter(|previous| previous.package != package)
                    {
                        clear(&previous.package);
                    }
                    wanted = Some(Wanted {
                        package,
                        known: BTreeSet::new(),
                        next_poll: Instant::now(),
                    });
                }
                Job::Stop(package) => {
                    if wanted
                        .as_ref()
                        .is_some_and(|wanted| wanted.package == package)
                    {
                        wanted = None;
                    }
                    floors.remove(&package);
                    clear(&package);
                }
                Job::Floors(package, given) => floors.entry(package).or_default().extend(given),
            }
            next = jobs.try_recv().ok();
        }
        for (package, given) in floors {
            let floors: Vec<(u32, u32, u32)> = given
                .into_iter()
                .map(|(tid, (floor, ceiling))| (tid, floor, ceiling))
                .collect();
            let body = serde_json::json!({
                "command": "thread_floors",
                "package": package,
                "user": 0,
                "floors": floors,
            });
            if let Err(error) = request(&body) {
                eprintln!("Droidloom thread floors for {package}: {error}");
            }
        }
        if let Some(wanted) = wanted
            .as_mut()
            .filter(|wanted| wanted.next_poll <= Instant::now())
        {
            wanted.next_poll = Instant::now() + POLL;
            match counters(&wanted.package, &wanted.known) {
                Ok((busy, added)) => {
                    let busy: BTreeSet<u32> = busy.into_iter().collect();
                    let removed: Vec<u32> = wanted.known.difference(&busy).copied().collect();
                    wanted.known.retain(|tid| busy.contains(tid));
                    wanted.known.extend(added.iter().map(|(tid, _)| *tid));
                    if !added.is_empty() || !removed.is_empty() {
                        let _ = handovers.send(Handover {
                            package: wanted.package.clone(),
                            added,
                            removed,
                        });
                    }
                }
                Err(error) => {
                    eprintln!("Droidloom content counters for {}: {error}", wanted.package)
                }
            }
        }
    }
}

fn clear(package: &str) {
    let body = serde_json::json!({
        "command": "thread_floors",
        "package": package,
        "user": 0,
        "clear": true,
    });
    if let Err(error) = request(&body) {
        eprintln!("Droidloom thread floors for {package}: {error}");
    }
}

fn connect(body: &serde_json::Value) -> Result<UnixStream, String> {
    let mut stream = UnixStream::connect(CONTROL_SOCKET).map_err(|error| error.to_string())?;
    let _ = stream.set_read_timeout(Some(TIMEOUT));
    let _ = stream.set_write_timeout(Some(TIMEOUT));
    stream
        .write_all(body.to_string().as_bytes())
        .and_then(|()| stream.shutdown(std::net::Shutdown::Write))
        .map_err(|error| error.to_string())?;
    Ok(stream)
}

fn check(reply: &serde_json::Value) -> Result<(), String> {
    if reply["ok"] == true {
        Ok(())
    } else {
        Err(reply["message"].as_str().unwrap_or("refused").to_owned())
    }
}

fn request(body: &serde_json::Value) -> Result<(), String> {
    let stream = connect(body)?;
    let mut reply = String::new();
    stream
        .take(MAX_RESPONSE)
        .read_to_string(&mut reply)
        .map_err(|error| error.to_string())?;
    check(&serde_json::from_str(reply.trim()).map_err(|error| error.to_string())?)
}

/// `package`'s busy threads, and counters of those not in `known`.
type Counted = (Vec<u32>, Vec<(u32, Vec<OwnedFd>)>);

fn counters(package: &str, known: &BTreeSet<u32>) -> Result<Counted, String> {
    let body = serde_json::json!({
        "command": "content_counters",
        "package": package,
        "user": 0,
        "known": known,
    });
    let stream = connect(&body)?;
    let (mut reply, descriptors) =
        receive_with_descriptors(&stream).map_err(|error| error.to_string())?;
    (&stream)
        .take(MAX_RESPONSE)
        .read_to_end(&mut reply)
        .map_err(|error| error.to_string())?;
    let reply: serde_json::Value =
        serde_json::from_slice(&reply).map_err(|error| error.to_string())?;
    check(&reply)?;
    let content = &reply["content"];
    let busy = content["busy"]
        .as_array()
        .map(|busy| {
            busy.iter()
                .filter_map(|tid| u32::try_from(tid.as_u64()?).ok())
                .collect()
        })
        .unwrap_or_default();
    let mut added = Vec::new();
    let mut descriptors = descriptors.into_iter();
    for entry in content["counters"].as_array().into_iter().flatten() {
        let (Some(tid), Some(count)) = (entry[0].as_u64(), entry[1].as_u64()) else {
            continue;
        };
        let counters: Vec<OwnedFd> = descriptors.by_ref().take(count as usize).collect();
        if counters.len() == count as usize
            && let Ok(tid) = u32::try_from(tid)
        {
            added.push((tid, counters));
        }
    }
    Ok((busy, added))
}

/// The first bytes of a response and the descriptors that came with them.
fn receive_with_descriptors(stream: &UnixStream) -> io::Result<(Vec<u8>, Vec<OwnedFd>)> {
    let mut data = vec![0u8; 4096];
    let payload = (MAX_DESCRIPTORS * std::mem::size_of::<libc::c_int>()) as u32;
    // SAFETY: CMSG_SPACE only computes a size.
    let space = unsafe { libc::CMSG_SPACE(payload) } as usize;
    // u64 words keep the control buffer aligned for cmsghdr.
    let mut control = vec![0u64; space.div_ceil(8)];
    // SAFETY: zero is a valid initial representation for msghdr.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    let mut vector = libc::iovec {
        iov_base: data.as_mut_ptr().cast(),
        iov_len: data.len(),
    };
    message.msg_iov = &raw mut vector;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = space;
    // SAFETY: every buffer outlives the call and its length is given.
    let read =
        unsafe { libc::recvmsg(stream.as_raw_fd(), &raw mut message, libc::MSG_CMSG_CLOEXEC) };
    if read < 0 {
        return Err(io::Error::last_os_error());
    }
    data.truncate(read as usize);
    let mut descriptors = Vec::new();
    // SAFETY: recvmsg filled valid cmsghdr records within the buffer; each
    // SCM_RIGHTS descriptor is new to this process and owned once.
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&message);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let first = libc::CMSG_DATA(header).cast::<libc::c_int>();
                let bytes = (*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                for index in 0..bytes / std::mem::size_of::<libc::c_int>() {
                    descriptors.push(OwnedFd::from_raw_fd(first.add(index).read_unaligned()));
                }
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
    }
    Ok((data, descriptors))
}
