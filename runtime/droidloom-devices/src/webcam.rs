//! Cameras from PipeWire, for hosts without braun: ordinary webcams through
//! the xdg-desktop-portal Camera portal, served to Android's camera
//! provider over braun's own session protocol, so the provider cannot tell
//! them apart.
//!
//! Android gets them only while the user allows it: the switch in
//! Droidloom's window, `{"webcams": true}` in
//! `$XDG_CONFIG_HOME/droidloom/camera-v1.json`, off while the file says
//! nothing ([`allowed`]). Off, the broker lists no webcam, ends the open
//! ones and closes its PipeWire connection; on, they come back as plugged
//! in.
//!
//! The portal is asked once, when a camera is first listed and its
//! `IsCameraPresent` says there is one: `AccessCamera`, then
//! `OpenPipeWireRemote`. That remote shows only camera nodes; the broker
//! keeps it, so cameras plugged in or unplugged later show in the next
//! list, and a watching provider hears of them ([`watch`]). Each camera streams in one mode chosen from the formats it offers
//! (see [`choose`]); its frames are read in place from PipeWire's buffers
//! and written once, as BGRA, into braun's preview slots. Photos are the
//! next frame, as JPEG. A camera unplugged while open ends its session's
//! stream with braun's `Failed(0, ..)`, as braun does when another app
//! takes the camera.

mod convert;
mod pipewire;
mod protocol;

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use droidloom_denial_ipc::{IpcError, SeqPacket};
use droidloom_device_protocol::{Camera, Facing};
use futures_lite::{StreamExt, future};
use zbus::zvariant::{OwnedValue, Value};

use convert::{Format, Rect};
use pipewire::{Core, Mode, Node, Stream};
use protocol::{MAX_MESSAGE, Reply, Request};

/// braun's D-Bus activation file: braun's package is installed.
const BRAUN_SERVICE: &str = "/usr/share/dbus-1/system-services/org.braun.service";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const CAMERA_PORTAL: &str = "org.freedesktop.portal.Camera";
const REQUEST: &str = "org.freedesktop.portal.Request";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// How long the portal may take to grant access: long enough for a host
/// that asks the user, short of the provider's five seconds per question.
const PORTAL_WAIT: Duration = Duration::from_secs(4);
/// Preview slots: one being written, one with the provider, one spare.
const SLOTS: usize = 3;
/// The largest frame streamed: what Android's stream sizes reach.
const MAX_WIDTH: u32 = 1920;
const MAX_PIXELS: u32 = 1920 * 1080;
/// Below this a camera streams only when nothing faster exists.
const SMOOTH_MILLIHERTZ: u64 = 24_000;
/// Android's streams run at 30 Hz at most; faster modes are worth no more.
const MAX_MILLIHERTZ: u64 = 30_000;
/// How soon a watcher hears of a camera plugged in or unplugged.
const WATCH_EVERY: Duration = Duration::from_secs(1);
/// How often the portal is asked whether a camera is present, while none was.
const PRESENCE_EVERY: Duration = Duration::from_secs(3);

/// The user's switch for webcams, beside Droidloom's other settings.
const SWITCH: &str = "droidloom/camera-v1.json";

/// The connection to the portal's PipeWire remote, once made.
static CORE: Mutex<Option<Arc<Core>>> = Mutex::new(None);
/// The session whose camera streams: the one that opened last.
static WANTED: AtomicU64 = AtomicU64::new(0);
static SESSIONS: AtomicU64 = AtomicU64::new(1);
/// What the switch said when last read; sessions end when it turns off.
static ALLOWED: AtomicBool = AtomicBool::new(false);

/// Whether braun serves this host's cameras: its package is installed.
pub fn braun_installed() -> bool {
    braun_installed_at(Path::new(BRAUN_SERVICE))
}

fn braun_installed_at(service: &Path) -> bool {
    service.is_file()
}

/// Whether the user lets Android use the webcams, read afresh; remembered
/// for the open sessions.
pub fn allowed() -> bool {
    let allowed = switch_file().is_some_and(|file| allowed_in(&file));
    ALLOWED.store(allowed, Ordering::SeqCst);
    allowed
}

fn switch_file() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|config| config.join(SWITCH))
}

fn allowed_in(file: &Path) -> bool {
    std::fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|switch| switch["webcams"].as_bool())
        .unwrap_or(false)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The session bus, connected when first needed and again after a failure.
static SESSION_BUS: Mutex<Option<zbus::Connection>> = Mutex::new(None);

async fn session_bus() -> Result<zbus::Connection, String> {
    let known = lock(&SESSION_BUS).clone();
    if let Some(bus) = known {
        return Ok(bus);
    }
    let bus = zbus::Connection::session()
        .await
        .map_err(|error| format!("no session bus: {error}"))?;
    *lock(&SESSION_BUS) = Some(bus.clone());
    Ok(bus)
}

/// The portal's PipeWire remote for cameras, when the portal says one is
/// present and grants access.
fn portal_remote() -> Result<Option<OwnedFd>, String> {
    let remote = future::block_on(portal_remote_on());
    if remote.is_err() {
        // A bus that failed is connected again next time.
        *lock(&SESSION_BUS) = None;
    }
    remote
}

async fn portal_remote_on() -> Result<Option<OwnedFd>, String> {
    {
        let bus = session_bus().await?;
        let present: OwnedValue = bus
            .call_method(
                Some(PORTAL),
                PORTAL_PATH,
                Some(PROPERTIES),
                "Get",
                &(CAMERA_PORTAL, "IsCameraPresent"),
            )
            .await
            .map_err(|error| format!("no Camera portal: {error}"))?
            .body()
            .deserialize()
            .map_err(|error| error.to_string())?;
        if !bool::try_from(present).unwrap_or(false) {
            return Ok(None);
        }

        static TOKENS: AtomicU64 = AtomicU64::new(1);
        let token = format!("droidloom{}", TOKENS.fetch_add(1, Ordering::Relaxed));
        let sender = bus
            .unique_name()
            .map(|name| name.trim_start_matches(':').replace('.', "_"))
            .unwrap_or_default();
        let path = format!("{PORTAL_PATH}/request/{sender}/{token}");
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(REQUEST)
            .and_then(|rule| rule.member("Response"))
            .and_then(|rule| rule.path(path.as_str()))
            .map_err(|error| error.to_string())?
            .build();
        // Subscribed before asking, so even an immediate answer arrives.
        let mut responses = zbus::MessageStream::for_match_rule(rule, &bus, Some(4))
            .await
            .map_err(|error| error.to_string())?;
        let options = HashMap::from([("handle_token", Value::from(token.as_str()))]);
        bus.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(CAMERA_PORTAL),
            "AccessCamera",
            &(options,),
        )
        .await
        .map_err(|error| format!("the Camera portal refused: {error}"))?;
        let response = future::or(async { responses.next().await }, async {
            async_io::Timer::after(PORTAL_WAIT).await;
            None
        })
        .await
        .ok_or("the Camera portal did not answer")?
        .map_err(|error| error.to_string())?;
        let (code, _): (u32, HashMap<String, OwnedValue>) = response
            .body()
            .deserialize()
            .map_err(|error| error.to_string())?;
        if code != 0 {
            return Err("camera access was not granted".into());
        }
        let options: HashMap<&str, Value<'_>> = HashMap::new();
        let remote: zbus::zvariant::OwnedFd = bus
            .call_method(
                Some(PORTAL),
                PORTAL_PATH,
                Some(CAMERA_PORTAL),
                "OpenPipeWireRemote",
                &(options,),
            )
            .await
            .map_err(|error| format!("no PipeWire remote for cameras: {error}"))?
            .body()
            .deserialize()
            .map_err(|error| error.to_string())?;
        Ok(Some(OwnedFd::from(remote)))
    }
}

/// The portal's PipeWire connection, made when first needed and again
/// after PipeWire went away; `None` while no camera is present or the user
/// does not allow them, and then the connection closes once the last
/// stream ends.
fn core() -> Result<Option<Arc<Core>>, String> {
    let mut core = lock(&CORE);
    if !allowed() {
        *core = None;
        return Ok(None);
    }
    if let Some(open) = core.as_ref()
        && !open.failed()
    {
        return Ok(Some(Arc::clone(open)));
    }
    *core = None;
    let Some(remote) = portal_remote()? else {
        return Ok(None);
    };
    let opened = Arc::new(
        Core::open(remote).map_err(|error| format!("PipeWire refused the cameras: {error}"))?,
    );
    *core = Some(Arc::clone(&opened));
    Ok(Some(opened))
}

/// How fast a mode runs. Where the camera states no rate, as libcamera's
/// never do, it is taken to run smoothly, and motion JPEG at full speed: a
/// webcam offers it for the sizes its raw frames are too slow at.
fn millihertz(mode: &Mode) -> u64 {
    if mode.fps_num == 0 {
        return match Format::from_number(mode.format) {
            Some(Format::Mjpg) => MAX_MILLIHERTZ,
            _ => SMOOTH_MILLIHERTZ,
        };
    }
    (u64::from(mode.fps_num) * 1000)
        .checked_div(u64::from(mode.fps_den))
        .unwrap_or(0)
}

/// The mode a camera streams in: the largest frame that runs smoothly, at
/// most 1080p, then the faster up to 30 Hz, then the format cheapest to
/// turn into BGRA. A camera with no smooth mode streams its largest.
pub fn choose(modes: &[Mode]) -> Option<Mode> {
    modes
        .iter()
        .filter(|mode| {
            Format::from_number(mode.format).is_some()
                && mode.width >= 2
                && mode.height >= 2
                && mode.width.max(mode.height) <= MAX_WIDTH
                && mode.width * mode.height <= MAX_PIXELS
                && millihertz(mode) > 0
        })
        .max_by_key(|mode| {
            let rate = millihertz(mode);
            let cost = Format::from_number(mode.format).map_or(u32::MAX, Format::cost);
            (
                rate >= SMOOTH_MILLIHERTZ,
                mode.width * mode.height,
                rate.min(MAX_MILLIHERTZ),
                std::cmp::Reverse(cost),
            )
        })
        .copied()
}

fn facing(node: &Node) -> Facing {
    match node.location.as_deref() {
        Some("front") => Facing::Front,
        Some("back") => Facing::Back,
        _ => Facing::External,
    }
}

/// The camera Android is told about, and the mode it streams in.
fn camera_of(node: &Node) -> Option<(Camera, Mode)> {
    let mode = choose(&node.modes)?;
    let name = if node.description.is_empty() {
        node.name.clone()
    } else {
        node.description.clone()
    };
    Some((
        Camera {
            id: node.name.clone(),
            name,
            facing: facing(node),
            width: mode.width,
            height: mode.height,
            zoom: 0.0,
            lens: false,
        },
        mode,
    ))
}

fn listed(nodes: &[Node]) -> Vec<Camera> {
    nodes
        .iter()
        .filter_map(camera_of)
        .map(|(camera, _)| camera)
        .collect()
}

/// The webcams PipeWire has now.
pub fn cameras() -> Vec<Camera> {
    match core() {
        Ok(Some(core)) => listed(&core.nodes().0),
        Ok(None) => Vec::new(),
        Err(reason) => {
            eprintln!("droidloom-devices: no webcams: {reason}");
            Vec::new()
        }
    }
}

/// Whether the peer closed `socket` within `timeout`.
pub fn closed_within(socket: &SeqPacket, timeout: Option<Duration>) -> io::Result<bool> {
    let mut poll = libc::pollfd {
        fd: socket.as_fd().as_raw_fd(),
        events: libc::POLLIN | libc::POLLRDHUP,
        revents: 0,
    };
    let timeout = timeout.map_or(-1, |timeout| {
        i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX)
    });
    loop {
        // SAFETY: one pollfd owned by this frame.
        let ready = unsafe { libc::poll(&raw mut poll, 1, timeout) };
        if ready >= 0 {
            // The watcher sends nothing more: anything readable is its end.
            return Ok(ready > 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Sends `send` the webcams now and whenever they change, until the
/// watcher closes `socket`. Once the portal's remote is open, PipeWire's
/// registry says when they change; before, the portal is asked again now
/// and then whether a camera is present. The user's switch is read as
/// often: turned off, the list is empty.
pub fn watch(socket: &SeqPacket, send: impl Fn(&[Camera]) -> io::Result<()>) -> io::Result<()> {
    let mut sent: Option<Vec<Camera>> = None;
    let mut seen = None;
    let mut told = false;
    loop {
        let core = match core() {
            Ok(core) => core,
            Err(reason) => {
                if !told {
                    eprintln!("droidloom-devices: no webcams yet: {reason}");
                    told = true;
                }
                None
            }
        };
        let generation = core.as_ref().map(|core| core.generation());
        if generation.is_none() || generation != seen {
            let now = core
                .as_ref()
                .map_or_else(Vec::new, |core| listed(&core.nodes().0));
            seen = generation;
            if sent.as_ref() != Some(&now) {
                send(&now)?;
                sent = Some(now);
            }
        }
        let look_again = if core.is_some() {
            WATCH_EVERY
        } else {
            PRESENCE_EVERY
        };
        if closed_within(socket, Some(look_again))? {
            return Ok(());
        }
    }
}

/// A new braun-style session; Android gets the returned end.
pub fn session() -> Result<OwnedFd, String> {
    let (ours, theirs) =
        SeqPacket::pair().map_err(|error| format!("no session socket: {error}"))?;
    let session = Session {
        id: SESSIONS.fetch_add(1, Ordering::Relaxed),
        socket: Arc::new(ours),
        zoom: 1.0,
    };
    std::thread::Builder::new()
        .name("webcam-session".into())
        .spawn(move || session.run())
        .map_err(|error| format!("no session thread: {error}"))?;
    theirs
        .as_fd()
        .try_clone_to_owned()
        .map_err(|error| format!("no session socket: {error}"))
}

/// A shared, writable mapping of a memfd: the preview slots.
struct Slots {
    fd: OwnedFd,
    data: *mut u8,
    length: usize,
}

// SAFETY: the mapping is owned by one session thread at a time.
unsafe impl Send for Slots {}

impl Slots {
    fn new(length: usize) -> io::Result<Self> {
        // SAFETY: a C string name; the descriptor is checked below.
        let raw =
            unsafe { libc::memfd_create(c"droidloom-camera-previews".as_ptr(), libc::MFD_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new descriptor this process owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let size = libc::off_t::try_from(length).map_err(io::Error::other)?;
        // SAFETY: sizes the memfd just made.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), size) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: maps the whole memfd; unmapped once, in Drop.
        let data = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if data == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            fd,
            data: data.cast(),
            length,
        })
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: `length` mapped bytes, handed out by this value only.
        unsafe { std::slice::from_raw_parts_mut(self.data, self.length) }
    }
}

impl Drop for Slots {
    fn drop(&mut self) {
        // SAFETY: the mapping made in new.
        unsafe { libc::munmap(self.data.cast(), self.length) };
    }
}

/// A photo waiting for the next frame.
struct Shot {
    shot: u32,
    size: Option<(u32, u32)>,
    file: File,
}

/// The camera a session has open.
struct Open {
    /// Dropped before `wake`, which it writes to.
    stream: Stream,
    wake: OwnedFd,
    name: String,
    mode: Mode,
    mirror: bool,
    slots: Slots,
    slot_bytes: usize,
    held: [bool; SLOTS],
    sequence: u64,
    scratch: Vec<u8>,
    shots: VecDeque<Shot>,
}

struct Session {
    id: u64,
    socket: Arc<SeqPacket>,
    zoom: f32,
}

fn tell(socket: &SeqPacket, reply: &Reply) -> bool {
    socket.send_record(&reply.encode(), &[]).is_ok()
}

/// Waits for the socket or the stream's wake-up; which are ready.
fn wait(socket: &SeqPacket, wake: Option<&OwnedFd>) -> io::Result<(bool, bool)> {
    let mut polls = [
        libc::pollfd {
            fd: socket.as_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake.map_or(-1, AsRawFd::as_raw_fd),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        // SAFETY: two pollfds owned by this frame; a negative fd is skipped.
        let ready = unsafe { libc::poll(polls.as_mut_ptr(), 2, 1000) };
        if ready >= 0 {
            return Ok((polls[0].revents != 0, polls[1].revents != 0));
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn eventfd() -> io::Result<OwnedFd> {
    // SAFETY: plain flags; the descriptor is checked below.
    let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new descriptor this process owns.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn drain(fd: &OwnedFd) {
    let mut count = [0u8; 8];
    // SAFETY: reads eight bytes into a local; nonblocking.
    unsafe { libc::read(fd.as_raw_fd(), count.as_mut_ptr().cast(), count.len()) };
}

impl Session {
    fn run(mut self) {
        let mut bytes = vec![0; MAX_MESSAGE];
        let mut open: Option<Open> = None;
        loop {
            let Ok((asked, woken)) = wait(&self.socket, open.as_ref().map(|open| &open.wake))
            else {
                return;
            };
            if asked {
                let record = match self.socket.receive_record_into(&mut bytes) {
                    Ok(record) => record,
                    Err(IpcError::Io(error)) if error.kind() == io::ErrorKind::Interrupted => {
                        continue;
                    }
                    Err(_) => return,
                };
                let Some(request) = Request::decode(record.bytes) else {
                    eprintln!(
                        "droidloom-devices: webcam session {}: unknown request",
                        self.id
                    );
                    continue;
                };
                let mut files = record.descriptors.into_iter();
                self.handle(request, files.next(), &mut open);
            }
            let Some(current) = open.as_mut() else {
                continue;
            };
            if WANTED.load(Ordering::SeqCst) != self.id {
                self.end(&mut open, "another app took the camera");
                continue;
            }
            if !ALLOWED.load(Ordering::SeqCst) {
                self.end(&mut open, "webcams are turned off in Droidloom");
                continue;
            }
            if let Some(error) = current.stream.error() {
                let reason = if error.raw_os_error() == Some(libc::ENODEV) {
                    format!("{} was unplugged", current.name)
                } else {
                    format!("{} stopped: {error}", current.name)
                };
                self.end(&mut open, &reason);
                continue;
            }
            if woken {
                drain(&current.wake);
                if !self.deliver(current) {
                    return;
                }
            }
        }
    }

    /// Ends the open camera with braun's `Failed(0, ..)`, failing the
    /// photos it still owed.
    fn end(&self, open: &mut Option<Open>, reason: &str) {
        if let Some(open) = open.take() {
            eprintln!("droidloom-devices: webcam session {}: {reason}", self.id);
            for shot in open.shots {
                tell(&self.socket, &Reply::Failed(shot.shot, reason.into()));
            }
            tell(&self.socket, &Reply::Failed(0, reason.into()));
        }
    }

    fn handle(&mut self, request: Request, file: Option<OwnedFd>, open: &mut Option<Open>) {
        match request {
            Request::Open(id) => {
                if open
                    .as_ref()
                    .is_some_and(|current| current.name == id && current.stream.error().is_none())
                {
                    return;
                }
                *open = None;
                match self.open(&id) {
                    Ok((opened, reply)) => {
                        if self
                            .socket
                            .send_record(&reply.encode(), &[opened.slots.fd.as_fd()])
                            .is_ok()
                        {
                            *open = Some(opened);
                        }
                    }
                    Err(reason) => {
                        eprintln!("droidloom-devices: webcam session {}: {reason}", self.id);
                        tell(&self.socket, &Reply::Failed(0, reason));
                    }
                }
            }
            Request::Close => *open = None,
            Request::Zoom(zoom) => self.zoom = zoom,
            Request::Focus(..) => {}
            Request::Release(slot) => {
                if let Some(held) = open
                    .as_mut()
                    .and_then(|open| open.held.get_mut(slot as usize))
                {
                    *held = false;
                }
            }
            Request::Shoot(shot, size) => match (open.as_mut(), file) {
                (Some(open), Some(file)) => open.shots.push_back(Shot {
                    shot,
                    size,
                    file: File::from(file),
                }),
                (None, _) => {
                    tell(
                        &self.socket,
                        &Reply::Failed(shot, "no camera is open".into()),
                    );
                }
                (Some(_), None) => {
                    tell(
                        &self.socket,
                        &Reply::Failed(shot, "no file for the photo".into()),
                    );
                }
            },
        }
    }

    /// Opens camera `id`: its stream, the preview slots and the reply
    /// that hands them over.
    fn open(&self, id: &str) -> Result<(Open, Reply), String> {
        WANTED.store(self.id, Ordering::SeqCst);
        let core = core()?.ok_or(if ALLOWED.load(Ordering::SeqCst) {
            "no camera is present"
        } else {
            "webcams are turned off in Droidloom"
        })?;
        let (nodes, _) = core.nodes();
        let node = nodes
            .iter()
            .find(|node| node.name == id)
            .ok_or_else(|| format!("no camera {id}"))?;
        let (camera, mode) =
            camera_of(node).ok_or_else(|| format!("{id} streams no format the broker reads"))?;
        let slot_bytes = mode.width as usize * mode.height as usize * 4;
        let slots = Slots::new(SLOTS * slot_bytes)
            .map_err(|error| format!("no preview memory: {error}"))?;
        let wake = eventfd().map_err(|error| format!("no eventfd: {error}"))?;
        let stream = core
            .stream(node.id, mode, wake.as_fd())
            .map_err(|error| format!("{} does not stream: {error}", camera.name))?;
        let reply = Reply::Opened {
            width: mode.width,
            height: mode.height,
            lens: false,
            slots: SLOTS as u32,
            slot_bytes: u32::try_from(slot_bytes).map_err(|_| "frame too large")?,
        };
        Ok((
            Open {
                stream,
                wake,
                name: camera.id,
                mode,
                mirror: camera.facing == Facing::Front,
                slots,
                slot_bytes,
                held: [false; SLOTS],
                sequence: 0,
                scratch: Vec::new(),
                shots: VecDeque::new(),
            },
            reply,
        ))
    }

    /// Writes the newest frame into a free slot and tells the provider;
    /// takes the photos waiting for it. False once the provider left.
    fn deliver(&self, open: &mut Open) -> bool {
        let area = convert::zoomed(
            open.mode.width as usize,
            open.mode.height as usize,
            self.zoom,
        );
        let free = open.held.iter().position(|held| !held);
        let shots: Vec<Shot> = open.shots.drain(..).collect();
        if free.is_none() && shots.is_empty() {
            // The provider still reads every slot; this frame is skipped.
            return true;
        }
        let slot_bytes = open.slot_bytes;
        let mirror = open.mirror;
        let Open {
            stream,
            slots,
            scratch,
            ..
        } = open;
        let done = stream.newest(|frame| {
            let photo = if shots.is_empty() {
                None
            } else {
                let mut bgra = vec![0; area.width * area.height * 4];
                Some(convert::to_bgra(frame, area, false, &mut bgra, scratch).map(|()| bgra))
            };
            let preview = free.map(|slot| {
                let out = &mut slots.bytes_mut()[slot * slot_bytes..(slot + 1) * slot_bytes];
                convert::to_bgra(frame, area, mirror, out, scratch).map(|()| slot)
            });
            (photo, preview)
        });
        let Some((photo, preview)) = done else {
            // No frame after all: the photos wait for the next one.
            open.shots.extend(shots);
            return true;
        };
        if let Some(photo) = photo {
            match photo {
                Ok(bgra) => {
                    for shot in shots {
                        if !tell(&self.socket, &Reply::Captured(shot.shot)) {
                            return false;
                        }
                        develop(Arc::clone(&self.socket), shot, bgra.clone(), area);
                    }
                }
                Err(error) => {
                    for shot in shots {
                        tell(&self.socket, &Reply::Failed(shot.shot, error.to_string()));
                    }
                }
            }
        }
        match preview {
            Some(Ok(slot)) => {
                open.held[slot] = true;
                open.sequence += 1;
                let frame = Reply::Frame {
                    slot: u32::try_from(slot).unwrap_or(0),
                    width: u32::try_from(area.width).unwrap_or(0),
                    height: u32::try_from(area.height).unwrap_or(0),
                    sequence: open.sequence,
                };
                tell(&self.socket, &frame)
            }
            Some(Err(error)) => {
                eprintln!("droidloom-devices: webcam session {}: {error}", self.id);
                true
            }
            None => true,
        }
    }
}

/// Writes photo `shot` from `bgra`, the frame's `area`, on a thread of its
/// own, and says when it is written.
fn develop(socket: Arc<SeqPacket>, mut shot: Shot, bgra: Vec<u8>, area: Rect) {
    std::thread::spawn(move || {
        let width = area.width;
        let whole = Rect {
            x: 0,
            y: 0,
            width,
            height: area.height,
        };
        let written = match shot.size {
            Some((target_width, target_height)) => {
                let (target_width, target_height) = (target_width as usize, target_height as usize);
                let middle = convert::aspect(whole, target_width, target_height);
                let scaled = convert::scale(&bgra, width, middle, target_width, target_height);
                convert::jpeg(&scaled, target_width, target_height)
            }
            None => convert::jpeg(&bgra, width, area.height),
        }
        .and_then(|jpeg| {
            shot.file
                .write_all(&jpeg)
                .map_err(|error| error.to_string())
        });
        let reply = match written {
            Ok(()) => Reply::Saved(shot.shot),
            Err(reason) => Reply::Failed(shot.shot, format!("writing the photo: {reason}")),
        };
        tell(&socket, &reply);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The switch is on only where the file says so; off without it.
    #[test]
    fn webcams_wait_for_the_users_switch() {
        let folder =
            std::env::temp_dir().join(format!("droidloom-webcam-switch-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("camera-v1.json");
        assert!(!allowed_in(&file));
        for (written, allowed) in [
            ("{\"webcams\": true}", true),
            ("{\"webcams\": false}", false),
            ("{}", false),
            ("{\"webcams\": \"yes\"}", false),
            ("not json", false),
        ] {
            std::fs::write(&file, written).unwrap();
            assert_eq!(allowed_in(&file), allowed, "{written}");
        }
        std::fs::remove_dir_all(&folder).unwrap();
    }

    fn mode(format: Format, width: u32, height: u32, fps: u32) -> Mode {
        Mode {
            format: format.number(),
            width,
            height,
            fps_num: fps,
            fps_den: 1,
        }
    }

    #[test]
    fn a_usual_usb_webcam_streams_1080p_mjpeg() {
        // YUYV is slow at large sizes over USB 2; MJPEG is not.
        let modes = [
            mode(Format::Yuy2, 640, 480, 30),
            mode(Format::Yuy2, 1280, 720, 10),
            mode(Format::Yuy2, 1920, 1080, 5),
            mode(Format::Mjpg, 640, 480, 30),
            mode(Format::Mjpg, 1280, 720, 30),
            mode(Format::Mjpg, 1920, 1080, 30),
        ];
        assert_eq!(choose(&modes), Some(mode(Format::Mjpg, 1920, 1080, 30)));
    }

    #[test]
    fn raw_wins_over_mjpeg_at_the_same_size_and_rate() {
        let modes = [
            mode(Format::Mjpg, 1280, 720, 60),
            mode(Format::Yuy2, 1280, 720, 30),
            mode(Format::Nv12, 1280, 720, 30),
        ];
        assert_eq!(choose(&modes), Some(mode(Format::Nv12, 1280, 720, 30)));
    }

    #[test]
    fn frames_past_1080p_are_left_out() {
        let modes = [
            mode(Format::Mjpg, 3840, 2160, 30),
            mode(Format::Mjpg, 2560, 1440, 30),
            mode(Format::Mjpg, 1280, 720, 30),
        ];
        assert_eq!(choose(&modes), Some(mode(Format::Mjpg, 1280, 720, 30)));
    }

    #[test]
    fn a_slow_camera_still_streams() {
        let modes = [
            mode(Format::Yuy2, 640, 480, 15),
            mode(Format::Yuy2, 320, 240, 15),
        ];
        assert_eq!(choose(&modes), Some(mode(Format::Yuy2, 640, 480, 15)));
        assert_eq!(choose(&[]), None);
    }

    #[test]
    fn a_camera_that_states_no_rate_is_taken_to_be_smooth() {
        let modes = [
            mode(Format::Nv12, 640, 480, 0),
            mode(Format::Yuy2, 1280, 720, 0),
            mode(Format::Nv12, 1280, 720, 0),
            mode(Format::Nv12, 1920, 1080, 5),
            mode(Format::Nv12, 4096, 3072, 0),
        ];
        assert_eq!(choose(&modes), Some(mode(Format::Nv12, 1280, 720, 0)));
        // At the same size a rate the camera states is worth more.
        let modes = [
            mode(Format::Yuy2, 1280, 720, 30),
            mode(Format::Nv12, 1280, 720, 0),
        ];
        assert_eq!(choose(&modes), Some(modes[0]));
    }

    #[test]
    fn a_usb_webcam_behind_libcamera_streams_mjpeg_too() {
        let modes = [
            mode(Format::Yuy2, 1280, 720, 0),
            mode(Format::Mjpg, 1920, 1080, 0),
            mode(Format::Yuy2, 1920, 1080, 0),
        ];
        assert_eq!(choose(&modes), Some(modes[1]));
    }

    #[test]
    fn nodes_become_external_cameras_unless_libcamera_knows() {
        let mut node = Node {
            id: 40,
            name: "v4l2_input.pci-0000_00_14.0-usb-0_2_1.0".into(),
            description: "HD Webcam".into(),
            location: None,
            modes: vec![mode(Format::Yuy2, 1280, 720, 30)],
        };
        let (camera, chosen) = camera_of(&node).unwrap();
        assert_eq!(
            camera,
            Camera {
                id: node.name.clone(),
                name: "HD Webcam".into(),
                facing: Facing::External,
                width: 1280,
                height: 720,
                zoom: 0.0,
                lens: false,
            }
        );
        assert_eq!(chosen, node.modes[0]);
        node.location = Some("front".into());
        assert_eq!(camera_of(&node).unwrap().0.facing, Facing::Front);
        node.modes.clear();
        assert!(camera_of(&node).is_none());
    }

    #[test]
    fn braun_is_found_by_its_package() {
        let folder = std::env::temp_dir().join(format!("droidloom-braun-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let service = folder.join("org.braun.service");
        assert!(!braun_installed_at(&service));
        std::fs::write(&service, "[D-BUS Service]\nName=org.braun\n").unwrap();
        assert!(braun_installed_at(&service));
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
