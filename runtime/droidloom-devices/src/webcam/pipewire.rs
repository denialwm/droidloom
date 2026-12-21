//! Safe handles over `pipewire.c`: one connection to the Camera portal's
//! PipeWire remote with the cameras it shows, and one stream per open
//! camera whose newest frame is read in place.

use std::ffi::{CStr, c_char, c_int};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, IntoRawFd, OwnedFd};
use std::ptr::NonNull;
use std::sync::Arc;

use super::convert::{Format, Frame, Plane};

/// One way a camera streams, as the C adapter lists it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Mode {
    /// The adapter's [`Format`] number.
    pub format: u32,
    /// Pixels across.
    pub width: u32,
    /// Rows.
    pub height: u32,
    /// Frames per `fps_den` seconds, at most.
    pub fps_num: u32,
    /// See `fps_num`.
    pub fps_den: u32,
}

#[repr(C)]
struct NodeInfo {
    id: u32,
    name: *const c_char,
    description: *const c_char,
    location: *const c_char,
    modes: *const Mode,
    n_modes: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawPlane {
    data: *const u8,
    size: u32,
    stride: i32,
}

#[repr(C)]
struct RawFrame {
    format: u32,
    width: u32,
    height: u32,
    planes: u32,
    plane: [RawPlane; 4],
}

#[repr(C)]
struct RawCore {
    _private: [u8; 0],
}

#[repr(C)]
struct RawStream {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn dlc_core_open(fd: c_int, error: *mut c_int) -> *mut RawCore;
    fn dlc_core_close(core: *mut RawCore);
    fn dlc_core_lock(core: *mut RawCore);
    fn dlc_core_unlock(core: *mut RawCore);
    fn dlc_core_error(core: *const RawCore) -> c_int;
    fn dlc_core_generation(core: *const RawCore) -> u64;
    fn dlc_core_nodes(core: *mut RawCore, out: *mut NodeInfo, max: usize) -> usize;
    fn dlc_stream_open(
        core: *mut RawCore,
        id: u32,
        mode: *const Mode,
        eventfd: c_int,
        error: *mut c_int,
    ) -> *mut RawStream;
    fn dlc_stream_close(stream: *mut RawStream);
    fn dlc_stream_error(stream: *mut RawStream) -> c_int;
    fn dlc_stream_frame(stream: *mut RawStream, frame: *mut RawFrame) -> c_int;
    fn dlc_stream_done(stream: *mut RawStream);
}

/// A camera node the portal's remote shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    /// PipeWire's global id, for this connection.
    pub id: u32,
    /// `node.name`: stable while the camera stays on its port.
    pub name: String,
    /// What the user calls it.
    pub description: String,
    /// libcamera's `front`, `back` or `external`, when libcamera knows.
    pub location: Option<String>,
    /// Every way it streams.
    pub modes: Vec<Mode>,
}

/// The connection to the portal's PipeWire remote.
pub struct Core(NonNull<RawCore>);

// SAFETY: every adapter call takes the thread loop's lock itself, or runs
// between dlc_core_lock and dlc_core_unlock.
unsafe impl Send for Core {}
// SAFETY: see Send.
unsafe impl Sync for Core {}

fn text(pointer: *const c_char) -> Option<String> {
    // SAFETY: the adapter's strings are NUL-terminated and live while the
    // loop is locked.
    (!pointer.is_null()).then(|| {
        unsafe { CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned()
    })
}

impl Core {
    /// Connects over the portal's remote and waits until the cameras and
    /// their formats are known.
    pub fn open(remote: OwnedFd) -> io::Result<Self> {
        let mut error = 0;
        // SAFETY: the adapter takes the descriptor, also on failure.
        let core = unsafe { dlc_core_open(remote.into_raw_fd(), &raw mut error) };
        NonNull::new(core)
            .map(Self)
            .ok_or_else(|| io::Error::from_raw_os_error(error))
    }

    /// PipeWire's error, once the connection failed.
    pub fn failed(&self) -> bool {
        // SAFETY: a plain read of an int the loop writes; a stale value only
        // delays noticing by one call.
        unsafe { dlc_core_error(self.0.as_ptr()) != 0 }
    }

    /// The cameras now, and their [`Core::generation`].
    pub fn nodes(&self) -> (Vec<Node>, u64) {
        let core = self.0.as_ptr();
        let mut infos = Vec::with_capacity(32);
        // SAFETY: the lock keeps the adapter's nodes alive while they are
        // copied; `infos` has room for the count passed.
        unsafe {
            dlc_core_lock(core);
            let count = dlc_core_nodes(core, infos.as_mut_ptr(), infos.capacity());
            infos.set_len(count);
        }
        let nodes = infos
            .iter()
            .map(|info| Node {
                id: info.id,
                name: text(info.name).unwrap_or_else(|| format!("camera-{}", info.id)),
                description: text(info.description).unwrap_or_default(),
                location: text(info.location),
                modes: if info.modes.is_null() {
                    Vec::new()
                } else {
                    // SAFETY: `n_modes` modes, alive while locked.
                    unsafe { std::slice::from_raw_parts(info.modes, info.n_modes) }.to_vec()
                },
            })
            .collect();
        // SAFETY: as above; nothing borrowed survives the unlock.
        let generation = unsafe {
            let generation = dlc_core_generation(core);
            dlc_core_unlock(core);
            generation
        };
        (nodes, generation)
    }

    /// A number that changes when the cameras do.
    pub fn generation(&self) -> u64 {
        // SAFETY: a plain read of a counter the loop bumps; a stale value
        // only delays noticing a change by one look.
        unsafe { dlc_core_generation(self.0.as_ptr()) }
    }

    /// Streams node `id` in `mode`; `wake` hears of every frame and of the
    /// stream's end.
    pub fn stream(
        self: &Arc<Self>,
        id: u32,
        mode: Mode,
        wake: BorrowedFd<'_>,
    ) -> io::Result<Stream> {
        let mut error = 0;
        // SAFETY: the mode outlives the call; the eventfd outlives the
        // stream, which the caller drops first.
        let stream = unsafe {
            dlc_stream_open(
                self.0.as_ptr(),
                id,
                &raw const mode,
                wake.as_raw_fd(),
                &raw mut error,
            )
        };
        NonNull::new(stream)
            .map(|stream| Stream {
                stream,
                _core: Arc::clone(self),
            })
            .ok_or_else(|| io::Error::from_raw_os_error(error))
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        // SAFETY: every stream borrows the core and is gone by now.
        unsafe { dlc_core_close(self.0.as_ptr()) };
    }
}

/// One open camera's stream.
pub struct Stream {
    stream: NonNull<RawStream>,
    /// Kept until the stream is closed.
    _core: Arc<Core>,
}

// SAFETY: the adapter locks the loop around every stream call.
unsafe impl Send for Stream {}

impl Stream {
    /// Why the stream ended: unplugged, refused, or PipeWire gone.
    pub fn error(&self) -> Option<io::Error> {
        // SAFETY: a live stream.
        let error = unsafe { dlc_stream_error(self.stream.as_ptr()) };
        (error != 0).then(|| io::Error::from_raw_os_error(error))
    }

    /// Hands the newest frame to `read`, in PipeWire's own memory, which
    /// stays untouched until `read` returns. `None` when no frame is new.
    pub fn newest<T>(&self, read: impl FnOnce(&Frame<'_>) -> T) -> Option<T> {
        let mut raw = RawFrame {
            format: 0,
            width: 0,
            height: 0,
            planes: 0,
            plane: [RawPlane {
                data: std::ptr::null(),
                size: 0,
                stride: 0,
            }; 4],
        };
        // SAFETY: on 1 the frame describes mapped planes, held with the loop
        // locked until dlc_stream_done.
        if unsafe { dlc_stream_frame(self.stream.as_ptr(), &raw mut raw) } == 0 {
            return None;
        }
        let planes = raw.plane[..raw.planes.min(4) as usize]
            .iter()
            .map(|plane| Plane {
                // SAFETY: `size` bytes are mapped at `data` until done.
                data: unsafe { std::slice::from_raw_parts(plane.data, plane.size as usize) },
                stride: usize::try_from(plane.stride).unwrap_or(0),
            })
            .collect();
        let result = Format::from_number(raw.format).map(|format| {
            read(&Frame {
                format,
                width: raw.width as usize,
                height: raw.height as usize,
                planes,
            })
        });
        // SAFETY: the frame taken above; `read` no longer borrows it.
        unsafe { dlc_stream_done(self.stream.as_ptr()) };
        result
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: a live stream, closed once.
        unsafe { dlc_stream_close(self.stream.as_ptr()) };
    }
}
