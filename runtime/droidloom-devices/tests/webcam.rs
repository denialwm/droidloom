//! The broker serving live PipeWire cameras as Android's camera provider
//! sees them: listed, opened over braun's session protocol, previews in the
//! slots, a photo as JPEG, a camera unplugged while open and one plugged in
//! later, and the user's switch turning webcams off and on. Each test
//! publishes its own camera with GStreamer's
//! `videotestsrc` and `pipewiresink`. They need a PipeWire session, the
//! Camera portal and no braun on the host, so they run only when asked:
//! `cargo test -p droidloom-devices --test webcam -- --ignored`.

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use droidloom_camera::braun::{MAX_MESSAGE, Reply, Request};
use droidloom_denial_ipc::SeqPacket;
use droidloom_device_protocol::{Camera, MAX_RECORD, Message};

/// A process killed when the test ends.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A broker on its own camera socket, with its own Droidloom settings
/// folder.
struct Broker {
    _process: Process,
    folder: PathBuf,
    socket: PathBuf,
}

impl Broker {
    /// Sets the user's webcam switch, as Droidloom's window does.
    fn switch(&self, on: bool) {
        let file = self.folder.join("config/droidloom/camera-v1.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, format!("{{\"webcams\": {on}}}")).unwrap();
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

/// A broker with webcams switched `on`.
fn broker(test: &str, on: bool) -> Broker {
    let folder =
        std::env::temp_dir().join(format!("droidloom-webcam-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    let socket = folder.join("camera.sock");
    let config = folder.join("config");
    // SAFETY: credential query has no side effects.
    let uid = unsafe { libc::geteuid() }.to_string();
    let process = Process(
        Command::new(env!("CARGO_BIN_EXE_droidloom-devices"))
            .args([
                "--camera-socket",
                socket.to_str().unwrap(),
                "--camera-uid",
                &uid,
            ])
            .env("XDG_CONFIG_HOME", &config)
            .spawn()
            .expect("start the broker"),
    );
    let started = Instant::now();
    while !socket.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "no broker socket"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let broker = Broker {
        _process: process,
        folder,
        socket,
    };
    broker.switch(on);
    broker
}

/// A test camera, `format` at 1280x720 and 30 Hz.
fn test_camera(name: &str, format: &str) -> Process {
    let caps = format!("video/x-raw,format={format},width=1280,height=720,framerate=30/1");
    let properties = format!(
        "stream-properties=props,media.class=Video/Source,media.role=Camera,node.name={name}"
    );
    Process(
        Command::new("gst-launch-1.0")
            .args([
                "-q",
                "videotestsrc",
                "is-live=true",
                "!",
                &caps,
                "!",
                "pipewiresink",
                "mode=provide",
                &properties,
            ])
            .stdout(Stdio::null())
            .spawn()
            .expect("gst-launch-1.0 publishes the test camera"),
    )
}

fn ask(path: &Path, message: &Message) -> (Message, Vec<OwnedFd>) {
    let socket = SeqPacket::connect(path).expect("broker socket");
    socket.set_io_timeout(Duration::from_secs(10)).unwrap();
    socket.send_record(&message.encode(), &[]).unwrap();
    let mut bytes = vec![0; MAX_RECORD];
    let record = socket.receive_record_into(&mut bytes).unwrap();
    (Message::decode(record.bytes).unwrap(), record.descriptors)
}

fn listed(path: &Path, id: &str) -> Option<Camera> {
    let (Message::Cameras(cameras), _) = ask(path, &Message::CameraList) else {
        panic!("no camera list");
    };
    cameras.into_iter().find(|camera| camera.id == id)
}

/// Waits until the broker lists camera `id`.
fn wait_listed(path: &Path, id: &str) -> Camera {
    let started = Instant::now();
    loop {
        if let Some(camera) = listed(path, id) {
            return camera;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{id} never listed"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn receive(session: &SeqPacket, bytes: &mut [u8]) -> (Reply, Vec<OwnedFd>) {
    let record = session.receive_record_into(bytes).expect("a reply");
    (
        Reply::decode(record.bytes).expect("a known reply"),
        record.descriptors,
    )
}

/// A session with `camera` open: its socket, slots and their mapping.
struct Session {
    socket: SeqPacket,
    previews: *const u8,
    length: usize,
    slot_bytes: usize,
    width: u32,
    height: u32,
}

impl Session {
    fn open(path: &Path, camera: &Camera) -> Self {
        let (reply, mut fds) = ask(path, &Message::CameraConnect);
        assert_eq!(reply, Message::CameraSession);
        let socket = SeqPacket::from_owned_fd(fds.remove(0)).unwrap();
        socket.set_io_timeout(Duration::from_secs(5)).unwrap();
        socket
            .send_record(&Request::Open(camera.id.clone()).encode(), &[])
            .unwrap();
        let mut bytes = vec![0; MAX_MESSAGE];
        let (opened, mut memory) = receive(&socket, &mut bytes);
        let Reply::Opened {
            width,
            height,
            lens,
            slots,
            slot_bytes,
        } = opened
        else {
            panic!("not opened: {opened:?}");
        };
        assert_eq!((width, height, lens), (camera.width, camera.height, false));
        let memory = memory.remove(0);
        let length = slots as usize * slot_bytes as usize;
        // SAFETY: maps the slots read-only; unmapped in Drop.
        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ,
                libc::MAP_SHARED,
                memory.as_raw_fd(),
                0,
            )
        };
        assert_ne!(mapped, libc::MAP_FAILED);
        Self {
            socket,
            previews: mapped.cast(),
            length,
            slot_bytes: slot_bytes as usize,
            width,
            height,
        }
    }

    fn send(&self, request: &Request) {
        self.socket.send_record(&request.encode(), &[]).unwrap();
    }

    /// The next preview, released once checked; its size.
    fn preview(&self) -> (u32, u32) {
        let mut bytes = vec![0; MAX_MESSAGE];
        loop {
            let (reply, _) = receive(&self.socket, &mut bytes);
            match reply {
                Reply::Frame {
                    slot,
                    width,
                    height,
                    ..
                } => {
                    let start = slot as usize * self.slot_bytes;
                    // SAFETY: inside the mapping.
                    let pixels = unsafe {
                        std::slice::from_raw_parts(
                            self.previews.add(start),
                            width as usize * height as usize * 4,
                        )
                    };
                    assert!(pixels.chunks_exact(4).all(|pixel| pixel[3] == 255));
                    // videotestsrc's bars: not all one colour.
                    assert!(pixels.chunks_exact(4).any(|pixel| pixel != &pixels[..4]));
                    self.send(&Request::Release(slot));
                    return (width, height);
                }
                Reply::Failed(0, reason) => panic!("the camera failed: {reason}"),
                _ => {}
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: the mapping made in open.
        unsafe { libc::munmap(self.previews.cast_mut().cast(), self.length) };
    }
}

fn memfd() -> OwnedFd {
    // SAFETY: a C string name; checked below.
    let raw = unsafe { libc::memfd_create(c"photo".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(raw >= 0);
    // SAFETY: a new descriptor.
    unsafe { OwnedFd::from_raw_fd(raw) }
}

fn jpeg_size(jpeg: &[u8]) -> (u16, u16) {
    assert_eq!(&jpeg[..2], &[0xff, 0xd8]);
    let sof = jpeg
        .windows(2)
        .position(|marker| marker == [0xff, 0xc0])
        .expect("a baseline frame header");
    (
        u16::from_be_bytes([jpeg[sof + 7], jpeg[sof + 8]]),
        u16::from_be_bytes([jpeg[sof + 5], jpeg[sof + 6]]),
    )
}

fn check_previews_zoom_and_photo(format: &str) {
    let name = format!(
        "droidloom-test-{}-{}",
        format.to_lowercase(),
        std::process::id()
    );
    let _camera = test_camera(&name, format);
    let broker = broker(format, true);
    let camera = wait_listed(&broker.socket, &name);
    assert_eq!((camera.width, camera.height), (1280, 720));
    let session = Session::open(&broker.socket, &camera);
    for _ in 0..10 {
        assert_eq!(session.preview(), (session.width, session.height));
    }

    // Zoomed twice, previews are the middle half.
    session.send(&Request::Zoom(2.0));
    let started = Instant::now();
    while session.preview() != (session.width / 2, session.height / 2) {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "zoom not applied"
        );
    }
    session.send(&Request::Zoom(1.0));

    // A photo at 640x480: the middle of the frame at 4:3, then a whole one.
    for (shot, size, expected) in [(1, Some((640, 480)), (640, 480)), (2, None, (1280, 720))] {
        let photo = memfd();
        session
            .socket
            .send_record(&Request::Shoot(shot, size).encode(), &[photo.as_fd()])
            .unwrap();
        let mut bytes = vec![0; MAX_MESSAGE];
        let mut captured = false;
        loop {
            match receive(&session.socket, &mut bytes).0 {
                Reply::Captured(taken) if taken == shot => captured = true,
                Reply::Saved(saved) if saved == shot => break,
                Reply::Frame { slot, .. } => session.send(&Request::Release(slot)),
                other => panic!("photo failed: {other:?}"),
            }
        }
        assert!(captured);
        let file = File::from(photo);
        let mut jpeg = vec![0; file.metadata().unwrap().len() as usize];
        file.read_exact_at(&mut jpeg, 0).unwrap();
        assert_eq!(jpeg_size(&jpeg), expected);
    }
    session.send(&Request::Close);
}

#[test]
#[ignore = "needs PipeWire, the Camera portal and GStreamer"]
fn a_yuy2_webcam_previews_zooms_and_takes_photos() {
    check_previews_zoom_and_photo("YUY2");
}

#[test]
#[ignore = "needs PipeWire, the Camera portal and GStreamer"]
fn an_nv12_webcam_previews_zooms_and_takes_photos() {
    check_previews_zoom_and_photo("NV12");
}

/// A camera watch's lists, as they come.
fn watch(path: &Path) -> std::sync::mpsc::Receiver<Vec<Camera>> {
    let socket = SeqPacket::connect(path).expect("broker socket");
    socket
        .send_record(&Message::CameraWatch.encode(), &[])
        .unwrap();
    let (lists, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = vec![0; MAX_RECORD];
        while let Ok(record) = socket.receive_record_into(&mut bytes) {
            let Ok(Message::Cameras(cameras)) = Message::decode(record.bytes) else {
                panic!("a watch sends only camera lists");
            };
            if lists.send(cameras).is_err() {
                return;
            }
        }
    });
    received
}

/// Waits for a watched list where camera `id` is `present` or not.
fn watched(lists: &std::sync::mpsc::Receiver<Vec<Camera>>, id: &str, present: bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let cameras = lists
            .recv_timeout(remaining)
            .unwrap_or_else(|_| panic!("no list with {id} present: {present}"));
        if cameras.iter().any(|camera| camera.id == id) == present {
            return;
        }
    }
}

#[test]
#[ignore = "needs PipeWire, the Camera portal and GStreamer"]
fn a_webcam_plugged_in_later_is_watched_and_unplugging_ends_its_session() {
    let name = format!("droidloom-test-hotplug-{}", std::process::id());
    let broker = broker("hotplug", true);
    // Another camera keeps the portal's remote up before this one comes.
    let other = format!("droidloom-test-other-{}", std::process::id());
    let _other = test_camera(&other, "YUY2");
    let lists = watch(&broker.socket);
    watched(&lists, &other, true);
    assert!(listed(&broker.socket, &name).is_none());

    let camera_process = test_camera(&name, "YUY2");
    watched(&lists, &name, true);
    let camera = listed(&broker.socket, &name).expect("listed once watched");
    let session = Session::open(&broker.socket, &camera);
    session.preview();

    drop(camera_process);
    let mut bytes = vec![0; MAX_MESSAGE];
    loop {
        match receive(&session.socket, &mut bytes).0 {
            Reply::Failed(0, reason) => {
                assert!(reason.contains("unplugged"), "{reason}");
                break;
            }
            Reply::Frame { slot, .. } => session.send(&Request::Release(slot)),
            other => panic!("unexpected: {other:?}"),
        }
    }
    watched(&lists, &name, false);
    assert!(listed(&broker.socket, &name).is_none());
}

#[test]
#[ignore = "needs PipeWire, the Camera portal and GStreamer"]
fn webcams_wait_for_the_switch_and_turning_it_off_ends_their_sessions() {
    let name = format!("droidloom-test-switch-{}", std::process::id());
    let broker = broker("switch", false);
    let _camera = test_camera(&name, "YUY2");
    let lists = watch(&broker.socket);
    assert_eq!(lists.recv_timeout(Duration::from_secs(10)).unwrap(), []);
    std::thread::sleep(Duration::from_secs(2));
    assert!(listed(&broker.socket, &name).is_none());

    broker.switch(true);
    watched(&lists, &name, true);
    let camera = listed(&broker.socket, &name).expect("listed once on");
    let session = Session::open(&broker.socket, &camera);
    session.preview();

    broker.switch(false);
    let mut bytes = vec![0; MAX_MESSAGE];
    loop {
        match receive(&session.socket, &mut bytes).0 {
            Reply::Failed(0, reason) => {
                assert!(reason.contains("turned off"), "{reason}");
                break;
            }
            Reply::Frame { slot, .. } => session.send(&Request::Release(slot)),
            other => panic!("unexpected: {other:?}"),
        }
    }
    watched(&lists, &name, false);
    assert!(listed(&broker.socket, &name).is_none());
}
