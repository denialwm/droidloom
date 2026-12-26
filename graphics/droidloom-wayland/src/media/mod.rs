//! Android media sessions as MPRIS players on the desktop session bus. No work
//! runs on the render loop.
//!
//! `SystemUI` sends each active session as a whole record whenever it changes,
//! with its artwork only when the metadata changed, and a removal when the
//! session ends. Each player gets a bus connection of its own: MPRIS clients
//! tell players apart by the sender of their signals, so two players cannot
//! share one connection. A player's name exists only while its session does
//! and while Android is connected. Transport calls go back to Android by
//! player ID.
use async_io::Async;
use droidloom_denial_ipc::identity::{AndroidIds, aid};
use futures_lite::{
    future,
    io::{AsyncReadExt, AsyncWriteExt},
};
use serde::Deserialize;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Write as _,
    fs, io,
    os::unix::{
        fs::{FileTypeExt, OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};
use zbus::{
    Connection,
    fdo::RequestNameFlags,
    names::InterfaceName,
    object_server::SignalEmitter,
    zvariant::{ObjectPath, Value},
};

const ABI: u32 = 1;
const PATH: &str = "/org/mpris/MediaPlayer2";
const ROOT: &str = "org.mpris.MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const MAX_FRAME: usize = 1 << 20;
const MAX_PLAYERS: usize = 16;
// Bits of a record's `actions`.
const PLAY: u32 = 1;
const PAUSE: u32 = 2;
const NEXT: u32 = 4;
const PREVIOUS: u32 = 8;
const SEEK: u32 = 16;
const STOP: u32 = 32;
const RAISE: u32 = 64;
/// A position further than this from where the last one should have moved
/// to is a seek.
const SEEK_JUMP_MS: i64 = 1000;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub struct Bridge {
    stop: UnixStream,
    path: PathBuf,
}
impl Bridge {
    pub fn start(path: PathBuf) -> io::Result<Self> {
        match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_socket() => fs::remove_file(&path)?,
            Ok(_) => return Err(io::Error::other("media endpoint is not a socket")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        let listener = Async::new(UnixListener::bind(&path)?)?;
        // Private host parent and system-only guest mount protect this path.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
        let art = path.with_file_name("media");
        let (stop, stopped) = UnixStream::pair()?;
        let stopped = Async::new(stopped)?;
        std::thread::Builder::new()
            .name("droidloom-media".into())
            .spawn(move || {
                droidloom_cpu_placement::current(droidloom_cpu_placement::Role::Background);
                future::block_on(async move {
                    let framework = || AndroidIds::of_cell().host(aid::SYSTEM);
                    loop {
                        let result = future::race(serve(&listener, &art, None, framework), async {
                            let mut b = [0];
                            let _ = (&stopped).read(&mut b).await;
                            Ok(())
                        })
                        .await;
                        match result {
                            Ok(()) => break,
                            Err(error) => eprintln!("Droidloom media: {error}; retrying"),
                        }
                        let stop = future::race(
                            async {
                                async_io::Timer::after(Duration::from_secs(2)).await;
                                false
                            },
                            async {
                                let mut b = [0];
                                let _ = (&stopped).read(&mut b).await;
                                true
                            },
                        )
                        .await;
                        if stop {
                            break;
                        }
                    }
                    let _ = fs::remove_dir_all(&art);
                });
            })?;
        eprintln!("DROIDLOOM_MEDIA_ABI={ABI};");
        Ok(Self { stop, path })
    }
}
impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.stop.shutdown(std::net::Shutdown::Both);
        let _ = fs::remove_file(&self.path);
    }
}

/// One Android session as `SystemUI` sends it.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Record {
    id: u32,
    package: String,
    app: String,
    /// The launcher activity, `package/class`, or empty.
    component: String,
    user: u32,
    /// 0 stopped, 1 paused, 2 playing.
    status: u8,
    /// Milliseconds, as of sending.
    position: i64,
    /// Milliseconds; 0 when unknown.
    duration: i64,
    /// How fast the position moves; 0 while it holds still.
    rate: f64,
    actions: u32,
    title: String,
    artist: String,
    album: String,
    album_artist: String,
    media_id: String,
    /// JPEG as hex, only when the metadata changed; empty for none.
    #[serde(default)]
    art: Option<String>,
}
impl Record {
    fn valid(&self) -> bool {
        self.id != 0
            && !self.package.is_empty()
            && self.package.len() <= 256
            && self
                .package
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_')
            && (self.component.is_empty()
                || (self.component.len() <= 511
                    && self
                        .component
                        .strip_prefix(&self.package)
                        .is_some_and(|class| class.len() > 1 && class.starts_with('/'))))
            && self.status <= 2
            && self.position >= 0
            && self.duration >= 0
            && self.rate.is_finite()
            && (0.0..=16.0).contains(&self.rate)
            && self.actions < 128
            && [
                &self.app,
                &self.title,
                &self.artist,
                &self.album,
                &self.album_artist,
                &self.media_id,
            ]
            .iter()
            .all(|s| s.len() <= 4096 && !s.contains('\0'))
            && self.art.as_ref().is_none_or(|a| {
                a.len() <= MAX_FRAME && a.len() % 2 == 0 && a.bytes().all(|b| b.is_ascii_hexdigit())
            })
    }
    fn track(&self) -> (&str, &str, &str, &str) {
        (&self.media_id, &self.title, &self.artist, &self.album)
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Frame {
    Hello { abi: u32 },
    Player { player: Record },
    Remove { id: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    Play,
    Pause,
    PlayPause,
    Stop,
    Next,
    Previous,
    /// Milliseconds.
    Seek(i64),
    Raise,
}
impl Command {
    fn json(self, id: u32) -> serde_json::Value {
        let (action, position) = match self {
            Self::Play => ("play", None),
            Self::Pause => ("pause", None),
            Self::PlayPause => ("play_pause", None),
            Self::Stop => ("stop", None),
            Self::Next => ("next", None),
            Self::Previous => ("previous", None),
            Self::Seek(ms) => ("seek", Some(ms)),
            Self::Raise => ("raise", None),
        };
        let mut json = serde_json::json!({"type":"command","id":id,"action":action});
        if let Some(ms) = position {
            json["position"] = ms.into();
        }
        json
    }
}

/// What a player's properties are read from.
struct State {
    record: Record,
    /// When the record arrived; its position holds for this instant.
    at: Instant,
    track: u64,
    art_url: String,
}
type Shared = Arc<Mutex<State>>;
fn lock(state: &Shared) -> std::sync::MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}
impl State {
    #[allow(clippy::cast_possible_truncation)]
    fn position_ms(&self, now: Instant) -> i64 {
        let r = &self.record;
        let mut position = r.position;
        if r.status == 2 && r.rate > 0.0 {
            let elapsed = now.saturating_duration_since(self.at).as_secs_f64() * 1000.0;
            position = position.saturating_add((elapsed * r.rate) as i64);
        }
        if r.duration > 0 {
            position = position.min(r.duration);
        }
        position
    }
    fn can(&self, bit: u32) -> bool {
        self.record.actions & bit != 0
    }
    fn track_path(&self) -> ObjectPath<'static> {
        ObjectPath::try_from(format!("/org/droidloom/track/{}", self.track))
            .expect("digits make a valid object path")
    }
    fn status(&self) -> &'static str {
        match self.record.status {
            2 => "Playing",
            1 => "Paused",
            _ => "Stopped",
        }
    }
    /// MPRIS has no rate 0: a paused player keeps its normal rate.
    fn rate(&self) -> f64 {
        if self.record.rate > 0.0 {
            self.record.rate
        } else {
            1.0
        }
    }
    fn desktop_entry(&self) -> String {
        if self.record.component.is_empty() {
            String::new()
        } else {
            format!(
                "droidloom-{}",
                droidloom_contracts::applications::application_id(
                    self.record.user,
                    &self.record.component
                )
            )
        }
    }
    fn metadata(&self) -> HashMap<String, Value<'static>> {
        let r = &self.record;
        let mut map = HashMap::new();
        map.insert("mpris:trackid".into(), Value::from(self.track_path()));
        if r.duration > 0 {
            map.insert(
                "mpris:length".into(),
                Value::from(r.duration.saturating_mul(1000)),
            );
        }
        if !r.title.is_empty() {
            map.insert("xesam:title".into(), Value::from(r.title.clone()));
        }
        for (key, value) in [
            ("xesam:artist", &r.artist),
            ("xesam:albumArtist", &r.album_artist),
        ] {
            if !value.is_empty() {
                map.insert(key.into(), Value::from(vec![value.clone()]));
            }
        }
        if !r.album.is_empty() {
            map.insert("xesam:album".into(), Value::from(r.album.clone()));
        }
        if !self.art_url.is_empty() {
            map.insert("mpris:artUrl".into(), Value::from(self.art_url.clone()));
        }
        map
    }
    /// The root properties that can change, in a fixed order.
    fn root_values(&self) -> [(&'static str, Value<'static>); 3] {
        [
            ("Identity", Value::from(self.record.app.clone())),
            ("DesktopEntry", Value::from(self.desktop_entry())),
            ("CanRaise", Value::from(self.can(RAISE))),
        ]
    }
    /// The player properties that signal their changes, in a fixed order.
    fn player_values(&self) -> [(&'static str, Value<'static>); 10] {
        let rate = self.rate();
        [
            ("PlaybackStatus", Value::from(self.status())),
            ("Rate", Value::from(rate)),
            ("MinimumRate", Value::from(rate.min(1.0))),
            ("MaximumRate", Value::from(rate.max(1.0))),
            ("Metadata", Value::from(self.metadata())),
            ("CanGoNext", Value::from(self.can(NEXT))),
            ("CanGoPrevious", Value::from(self.can(PREVIOUS))),
            ("CanPlay", Value::from(self.can(PLAY))),
            ("CanPause", Value::from(self.can(PAUSE))),
            ("CanSeek", Value::from(self.can(SEEK))),
        ]
    }
}

struct Root {
    id: u32,
    state: Shared,
    commands: async_channel::Sender<(u32, Command)>,
}
#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) {
        if lock(&self.state).can(RAISE) {
            let _ = self.commands.try_send((self.id, Command::Raise));
        }
    }
    /// Android apps are not quit from outside; `CanQuit` says so.
    fn quit(&self) {}
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_raise(&self) -> bool {
        lock(&self.state).can(RAISE)
    }
    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn identity(&self) -> String {
        lock(&self.state).record.app.clone()
    }
    #[zbus(property)]
    fn desktop_entry(&self) -> String {
        lock(&self.state).desktop_entry()
    }
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        vec![]
    }
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        vec![]
    }
}

struct Controls {
    id: u32,
    state: Shared,
    commands: async_channel::Sender<(u32, Command)>,
}
impl Controls {
    fn send(&self, command: Command) {
        let _ = self.commands.try_send((self.id, command));
    }
}
#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Controls {
    fn next(&self) {
        self.send(Command::Next);
    }
    fn previous(&self) {
        self.send(Command::Previous);
    }
    fn pause(&self) {
        self.send(Command::Pause);
    }
    fn play_pause(&self) {
        self.send(Command::PlayPause);
    }
    /// Pauses an app that cannot stop: the nearest thing it handles.
    fn stop(&self) {
        let stop = lock(&self.state).can(STOP);
        self.send(if stop { Command::Stop } else { Command::Pause });
    }
    fn play(&self) {
        self.send(Command::Play);
    }
    /// `offset` in microseconds. Past the end is the next track, as MPRIS says.
    fn seek(&self, offset: i64) {
        let command = {
            let s = lock(&self.state);
            if !s.can(SEEK) {
                return;
            }
            let target = s
                .position_ms(Instant::now())
                .saturating_add(offset / 1000)
                .max(0);
            if target > s.record.duration {
                s.can(NEXT).then_some(Command::Next)
            } else {
                Some(Command::Seek(target))
            }
        };
        if let Some(command) = command {
            self.send(command);
        }
    }
    /// Only for the current track, and only inside it.
    fn set_position(&self, track: ObjectPath<'_>, position: i64) {
        let s = lock(&self.state);
        if s.can(SEEK)
            && track == s.track_path()
            && position >= 0
            && position / 1000 <= s.record.duration
        {
            drop(s);
            self.send(Command::Seek(position / 1000));
        }
    }
    fn open_uri(&self, _uri: &str) {}
    #[zbus(signal)]
    async fn seeked(emitter: &SignalEmitter<'_>, position: i64) -> zbus::Result<()>;
    #[zbus(property)]
    fn playback_status(&self) -> &'static str {
        lock(&self.state).status()
    }
    #[zbus(property)]
    fn rate(&self) -> f64 {
        lock(&self.state).rate()
    }
    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        lock(&self.state).rate().min(1.0)
    }
    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        lock(&self.state).rate().max(1.0)
    }
    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, Value<'static>> {
        lock(&self.state).metadata()
    }
    /// Android owns the volume; the host's output volume is Android's.
    #[zbus(property)]
    fn volume(&self) -> f64 {
        1.0
    }
    /// Microseconds, moving on from the last record while playing.
    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        lock(&self.state)
            .position_ms(Instant::now())
            .saturating_mul(1000)
    }
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        lock(&self.state).can(NEXT)
    }
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        lock(&self.state).can(PREVIOUS)
    }
    #[zbus(property)]
    fn can_play(&self) -> bool {
        lock(&self.state).can(PLAY)
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        lock(&self.state).can(PAUSE)
    }
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        lock(&self.state).can(SEEK)
    }
    #[zbus(property(emits_changed_signal = "const"))]
    fn can_control(&self) -> bool {
        true
    }
}

/// A player on the bus, and its artwork file.
struct Live {
    conn: Connection,
    state: Shared,
    art: Option<PathBuf>,
}

/// `org.mpris.MediaPlayer2.droidloom_<package>`, the package's dots as
/// underscores, so that clients which name a player by the part after the
/// prefix up to the first dot see the app. A second session of one app gets
/// MPRIS's `.instance` suffix.
fn bus_names(record: &Record) -> [String; 2] {
    let mut base = String::from("org.mpris.MediaPlayer2.droidloom_");
    base.extend(
        record
            .package
            .chars()
            .take(160)
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }),
    );
    if record.user != 0 {
        let _ = write!(base, "_u{}", record.user);
    }
    let instance = format!("{base}.instance{}", record.id);
    [base, instance]
}

struct Players<'a> {
    art_dir: &'a Path,
    address: Option<&'a str>,
    commands: async_channel::Sender<(u32, Command)>,
    live: BTreeMap<u32, Live>,
    /// Players the bus refused; tried again only after Android reconnects.
    refused: BTreeSet<u32>,
    art_serial: u64,
    tracks: u64,
}
impl Players<'_> {
    /// Objects are served before a name is requested, so no call is lost.
    /// Names are requested without queueing: a taken name must fail, not
    /// wait for its owner to leave.
    async fn connect(&self, id: u32, state: &Shared) -> Result<Connection> {
        let builder = match self.address {
            Some(address) => zbus::connection::Builder::address(address)?,
            None => zbus::connection::Builder::session()?,
        };
        let conn = builder
            .method_timeout(Duration::from_secs(3))
            .serve_at(
                PATH,
                Root {
                    id,
                    state: state.clone(),
                    commands: self.commands.clone(),
                },
            )?
            .serve_at(
                PATH,
                Controls {
                    id,
                    state: state.clone(),
                    commands: self.commands.clone(),
                },
            )?
            .build()
            .await?;
        let names = bus_names(&lock(state).record);
        for name in names {
            match conn
                .request_name_with_flags(name, RequestNameFlags::DoNotQueue.into())
                .await
            {
                Ok(_) => return Ok(conn),
                Err(zbus::Error::NameTaken) => (),
                Err(error) => return Err(error.into()),
            }
        }
        Err(zbus::Error::NameTaken.into())
    }

    /// Writes new artwork beside the old, which goes once the URL moved on:
    /// clients cache by URL.
    fn art(&mut self, id: u32, hex: &str) -> Option<PathBuf> {
        let bytes = hex::decode(hex).ok()?;
        if !bytes.starts_with(&[0xff, 0xd8, 0xff]) {
            return None;
        }
        self.art_serial += 1;
        let path = self.art_dir.join(format!("{id}-{}.jpg", self.art_serial));
        let tmp = path.with_extension("new");
        let written = (|| -> io::Result<()> {
            use std::io::Write;
            let mut file = fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(&bytes)?;
            fs::rename(&tmp, &path)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
            return None;
        }
        Some(path)
    }

    async fn update(&mut self, mut record: Record) {
        let id = record.id;
        let art = record.art.take();
        let now = Instant::now();
        if let Some(live) = self.live.get(&id) {
            let (old_root, old_player, seeked) = {
                let mut s = lock(&live.state);
                let old_root = s.root_values();
                let old_player = s.player_values();
                let expected = s.position_ms(now);
                let same_track = s.record.track() == record.track();
                if !same_track {
                    self.tracks += 1;
                    s.track = self.tracks;
                }
                let seeked = (same_track && (record.position - expected).abs() > SEEK_JUMP_MS)
                    .then_some(record.position.saturating_mul(1000));
                s.record = record;
                s.at = now;
                (old_root, old_player, seeked)
            };
            if let Some(hex) = art {
                let new = if hex.is_empty() {
                    None
                } else {
                    self.art(id, &hex)
                };
                let live = self.live.get_mut(&id).expect("present above");
                lock(&live.state).art_url = file_url(new.as_deref());
                if let Some(old) = std::mem::replace(&mut live.art, new) {
                    let _ = fs::remove_file(old);
                }
            }
            let live = &self.live[&id];
            let (root, player) = {
                let s = lock(&live.state);
                (s.root_values(), s.player_values())
            };
            emit(&live.conn, ROOT, &old_root, &root).await;
            emit(&live.conn, PLAYER, &old_player, &player).await;
            if let Some(position) = seeked
                && let Ok(emitter) = SignalEmitter::new(&live.conn, PATH)
            {
                let _ = Controls::seeked(&emitter, position).await;
            }
            return;
        }
        if self.refused.contains(&id) || self.live.len() >= MAX_PLAYERS {
            return;
        }
        self.tracks += 1;
        let art_path = art.filter(|a| !a.is_empty()).and_then(|a| self.art(id, &a));
        let art_url = file_url(art_path.as_deref());
        let state = Arc::new(Mutex::new(State {
            record,
            at: now,
            track: self.tracks,
            art_url,
        }));
        match self.connect(id, &state).await {
            Ok(conn) => {
                self.live.insert(
                    id,
                    Live {
                        conn,
                        state,
                        art: art_path,
                    },
                );
            }
            Err(error) => {
                eprintln!("Droidloom media: player {id} not on the bus ({error})");
                if let Some(path) = art_path {
                    let _ = fs::remove_file(path);
                }
                self.refused.insert(id);
            }
        }
    }

    fn remove(&mut self, id: u32) {
        self.refused.remove(&id);
        if let Some(live) = self.live.remove(&id)
            && let Some(path) = live.art
        {
            let _ = fs::remove_file(path);
        }
    }

    fn clear(&mut self) {
        let ids: Vec<u32> = self.live.keys().copied().collect();
        for id in ids {
            self.remove(id);
        }
        self.refused.clear();
    }
}

fn file_url(path: Option<&Path>) -> String {
    path.and_then(|p| url::Url::from_file_path(p).ok())
        .map(String::from)
        .unwrap_or_default()
}

/// One `PropertiesChanged` with every value that differs.
async fn emit<const N: usize>(
    conn: &Connection,
    interface: &'static str,
    old: &[(&'static str, Value<'static>); N],
    new: &[(&'static str, Value<'static>); N],
) {
    let changed: HashMap<&str, Value<'_>> = old
        .iter()
        .zip(new)
        .filter(|(a, b)| a.1 != b.1)
        .map(|(_, (name, value))| (*name, value.clone()))
        .collect();
    if changed.is_empty() {
        return;
    }
    if let Ok(emitter) = SignalEmitter::new(conn, PATH) {
        let _ = zbus::fdo::Properties::properties_changed(
            &emitter,
            InterfaceName::from_static_str_unchecked(interface),
            changed,
            Cow::Borrowed(&[]),
        )
        .await;
    }
}

struct Peer {
    socket: Async<UnixStream>,
    buffer: Vec<u8>,
    hello: bool,
}
impl Peer {
    fn ingest(&mut self, bytes: &[u8]) -> Result<Vec<Frame>> {
        self.buffer.extend_from_slice(bytes);
        let mut frames = vec![];
        while self.buffer.len() >= 4 {
            let length = u32::from_be_bytes(self.buffer[..4].try_into()?) as usize;
            if length == 0 || length > MAX_FRAME {
                return Err("invalid media frame".into());
            }
            if self.buffer.len() < length + 4 {
                break;
            }
            let frame: Frame = serde_json::from_slice(&self.buffer[4..length + 4])?;
            self.buffer.drain(..length + 4);
            match &frame {
                Frame::Hello { abi: ABI } if !self.hello => self.hello = true,
                Frame::Player { player } if self.hello && player.valid() => (),
                Frame::Remove { id } if self.hello && *id != 0 => (),
                _ => return Err("invalid media sequence".into()),
            }
            frames.push(frame);
        }
        Ok(frames)
    }
    async fn send(&self, message: &serde_json::Value) -> Result<()> {
        let body = serde_json::to_vec(message)?;
        let mut data = u32::try_from(body.len())?.to_be_bytes().to_vec();
        data.extend(body);
        future::race(
            async { (&self.socket).write_all(&data).await.map_err(Into::into) },
            async {
                async_io::Timer::after(Duration::from_secs(3)).await;
                Err("media command timeout".into())
            },
        )
        .await
    }
}

enum Event {
    Accept(io::Result<(Async<UnixStream>, std::os::unix::net::SocketAddr)>),
    Data(io::Result<Vec<u8>>),
    Command(std::result::Result<(u32, Command), async_channel::RecvError>),
}
async fn read_peer(peer: Option<&Peer>) -> Event {
    let Some(peer) = peer else {
        return future::pending().await;
    };
    let mut bytes = vec![0; 65536];
    Event::Data(match (&peer.socket).read(&mut bytes).await {
        Ok(n) => {
            bytes.truncate(n);
            Ok(bytes)
        }
        Err(e) => Err(e),
    })
}

/// Serves one Android peer at a time. `address` names a bus other than the
/// session's, for tests.
async fn serve(
    listener: &Async<UnixListener>,
    art_dir: &Path,
    address: Option<&str>,
    peer_uid: impl Fn() -> u32,
) -> Result<()> {
    let _ = fs::remove_dir_all(art_dir);
    fs::create_dir_all(art_dir)?;
    fs::set_permissions(art_dir, fs::Permissions::from_mode(0o700))?;
    let (commands, received) = async_channel::bounded(64);
    let mut players = Players {
        art_dir,
        address,
        commands,
        live: BTreeMap::new(),
        refused: BTreeSet::new(),
        art_serial: 0,
        tracks: 0,
    };
    let mut peer: Option<Peer> = None;
    loop {
        let event = future::race(
            future::race(
                async { Event::Accept(listener.accept().await) },
                read_peer(peer.as_ref()),
            ),
            async { Event::Command(received.recv().await) },
        )
        .await;
        match event {
            Event::Accept(Ok((socket, _))) => {
                if !crate::notifications::authenticated_peer(socket.get_ref(), peer_uid())? {
                    continue;
                }
                players.clear();
                peer = Some(Peer {
                    socket,
                    buffer: vec![],
                    hello: false,
                });
                eprintln!("Droidloom media: Android connected");
            }
            Event::Accept(Err(e)) => return Err(e.into()),
            Event::Data(Ok(bytes)) if !bytes.is_empty() => {
                let Some(current) = peer.as_mut() else {
                    continue;
                };
                let frames = match current.ingest(&bytes) {
                    Ok(frames) => frames,
                    Err(error) => {
                        eprintln!("Droidloom media: invalid Android frame ({error}); disconnected");
                        peer = None;
                        players.clear();
                        continue;
                    }
                };
                for frame in frames {
                    match frame {
                        Frame::Hello { .. } => {
                            let hello = serde_json::json!({"type":"hello","abi":ABI});
                            if peer.as_ref().expect("ingested").send(&hello).await.is_err() {
                                peer = None;
                                players.clear();
                                break;
                            }
                        }
                        Frame::Player { player } => players.update(player).await,
                        Frame::Remove { id } => players.remove(id),
                    }
                }
            }
            Event::Data(_) => {
                peer = None;
                players.clear();
            }
            Event::Command(Ok((id, command))) => {
                if let Some(current) = &peer
                    && players.live.contains_key(&id)
                    && current.send(&command.json(id)).await.is_err()
                {
                    peer = None;
                    players.clear();
                }
            }
            Event::Command(Err(_)) => return Err("media command channel closed".into()),
        }
    }
}

#[cfg(test)]
mod tests;
