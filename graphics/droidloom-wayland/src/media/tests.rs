use super::*;
use futures_lite::StreamExt;
use std::{
    io::{BufRead, BufReader},
    process::{Command as Process, Stdio},
};
use zbus::{MatchRule, MessageStream, Proxy, message::Type, zvariant::OwnedValue};

struct Bus(std::process::Child);
impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
const JPEG: &str = "ffd8ffe000104a464946";
fn record(id: u32) -> serde_json::Value {
    serde_json::json!({
        "id": id, "package": "test.app", "app": "Test", "component": "test.app/.Main",
        "user": 0, "status": 2, "position": 1000, "duration": 60000, "rate": 1.0,
        "actions": PLAY | PAUSE | NEXT | SEEK | RAISE, "title": "Song", "artist": "Artist",
        "album": "Album", "album_artist": "", "media_id": "song-1", "art": JPEG,
    })
}
async fn frame(socket: &Async<UnixStream>, value: &serde_json::Value) {
    let bytes = serde_json::to_vec(value).unwrap();
    // Split at non-record boundaries.
    for b in (bytes.len() as u32).to_be_bytes() {
        (&*socket).write_all(&[b]).await.unwrap();
    }
    for chunk in bytes.chunks(97) {
        (&*socket).write_all(chunk).await.unwrap();
    }
}
async fn timeout<T>(f: impl std::future::Future<Output = T>) -> T {
    future::race(f, async {
        async_io::Timer::after(Duration::from_secs(5)).await;
        panic!("media test timed out")
    })
    .await
}
async fn reply(socket: &Async<UnixStream>) -> serde_json::Value {
    let mut header = [0; 4];
    timeout((&*socket).read_exact(&mut header)).await.unwrap();
    let mut bytes = vec![0; u32::from_be_bytes(header) as usize];
    timeout((&*socket).read_exact(&mut bytes)).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}
async fn quiet(socket: &Async<UnixStream>) {
    let mut byte = [0];
    future::race(
        async {
            let n = (&*socket).read(&mut byte).await.unwrap();
            panic!("unexpected command bytes: {n}");
        },
        async_io::Timer::after(Duration::from_millis(150)),
    )
    .await;
}
async fn has_name(conn: &Connection, name: &str) -> bool {
    let bus = zbus::fdo::DBusProxy::new(conn).await.unwrap();
    bus.list_names()
        .await
        .unwrap()
        .iter()
        .any(|n| n.as_str() == name)
}
async fn until_name(conn: &Connection, name: &str, present: bool) {
    timeout(async {
        while has_name(conn, name).await != present {
            async_io::Timer::after(Duration::from_millis(20)).await;
        }
    })
    .await;
}
/// Reads every property from the player, as an MPRIS client polling `Position` does.
async fn uncached<'a>(conn: &Connection, name: &'a str, interface: &'a str) -> Proxy<'a> {
    zbus::proxy::Builder::new(conn)
        .destination(name)
        .unwrap()
        .path(PATH)
        .unwrap()
        .interface(interface)
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap()
}
async fn property<T: TryFrom<OwnedValue>>(proxy: &Proxy<'_>, name: &str) -> T
where
    T::Error: Into<zbus::Error>,
{
    proxy.get_property::<T>(name).await.unwrap()
}

#[test]
#[allow(clippy::too_many_lines)]
fn android_sessions_become_mpris_players() {
    let mut child = Process::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address=1"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut address = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut address)
        .unwrap();
    let _bus = Bus(child);
    let address = address.trim().to_owned();
    future::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("media.sock");
        let art_dir = dir.path().join("media");
        let listener = Async::new(UnixListener::bind(&path).unwrap()).unwrap();
        let client = zbus::connection::Builder::address(address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        let bridge = serve(&listener, &art_dir, Some(&address), || uid);
        let checks = async {
            let name = "org.mpris.MediaPlayer2.droidloom_test_app";
            let socket = Async::<UnixStream>::connect(&path).await.unwrap();
            frame(&socket, &serde_json::json!({"type":"hello","abi":1})).await;
            assert_eq!(
                reply(&socket).await,
                serde_json::json!({"type":"hello","abi":1})
            );
            frame(
                &socket,
                &serde_json::json!({"type":"player","player":record(1)}),
            )
            .await;
            until_name(&client, name, true).await;

            let root = uncached(&client, name, ROOT).await;
            let player = uncached(&client, name, PLAYER).await;
            assert_eq!(property::<String>(&root, "Identity").await, "Test");
            let entry = format!(
                "droidloom-{}",
                droidloom_contracts::applications::application_id(0, "test.app/.Main")
            );
            assert_eq!(property::<String>(&root, "DesktopEntry").await, entry);
            assert!(property::<bool>(&root, "CanRaise").await);
            assert!(!property::<bool>(&root, "CanQuit").await);
            assert_eq!(
                property::<String>(&player, "PlaybackStatus").await,
                "Playing"
            );
            assert!(property::<bool>(&player, "CanSeek").await);
            assert!(!property::<bool>(&player, "CanGoPrevious").await);
            let position = property::<i64>(&player, "Position").await;
            assert!(
                (1_000_000..3_000_000).contains(&position),
                "position {position}"
            );
            let metadata: HashMap<String, OwnedValue> = property(&player, "Metadata").await;
            assert_eq!(
                String::try_from(metadata["xesam:title"].clone()).unwrap(),
                "Song"
            );
            assert_eq!(
                Vec::<String>::try_from(metadata["xesam:artist"].clone()).unwrap(),
                ["Artist"]
            );
            assert_eq!(
                i64::try_from(metadata["mpris:length"].clone()).unwrap(),
                60_000_000
            );
            let art = String::try_from(metadata["mpris:artUrl"].clone()).unwrap();
            let art = url::Url::parse(&art).unwrap().to_file_path().unwrap();
            assert_eq!(hex::encode(fs::read(&art).unwrap()), JPEG);
            let track = ObjectPath::try_from(metadata["mpris:trackid"].clone()).unwrap();

            // Pausing near where playback was: one change, no seek.
            let rule = MatchRule::builder()
                .msg_type(Type::Signal)
                .sender(name)
                .unwrap()
                .path(PATH)
                .unwrap()
                .build();
            let mut signals = MessageStream::for_match_rule(rule, &client, Some(16))
                .await
                .unwrap();
            let mut paused = record(1);
            paused["status"] = 1.into();
            paused["rate"] = 0.0.into();
            paused["position"] = 1200.into();
            paused.as_object_mut().unwrap().remove("art");
            frame(
                &socket,
                &serde_json::json!({"type":"player","player":paused}),
            )
            .await;
            let message = timeout(signals.next()).await.unwrap().unwrap();
            assert_eq!(
                message.header().member().unwrap().as_str(),
                "PropertiesChanged"
            );
            let (interface, changed, _): (String, HashMap<String, OwnedValue>, Vec<String>) =
                message.body().deserialize().unwrap();
            assert_eq!(interface, PLAYER);
            assert_eq!(changed.keys().collect::<Vec<_>>(), ["PlaybackStatus"]);
            // Paused, the position holds; the artwork stays without being resent.
            async_io::Timer::after(Duration::from_millis(50)).await;
            assert_eq!(property::<i64>(&player, "Position").await, 1_200_000);
            assert!(art.exists());

            // A jump is a seek.
            paused["position"] = 30000.into();
            frame(
                &socket,
                &serde_json::json!({"type":"player","player":paused}),
            )
            .await;
            let message = timeout(signals.next()).await.unwrap().unwrap();
            assert_eq!(message.header().member().unwrap().as_str(), "Seeked");
            assert_eq!(message.body().deserialize::<i64>().unwrap(), 30_000_000);

            // Transport calls reach Android by player ID.
            let _: () = player.call("PlayPause", &()).await.unwrap();
            assert_eq!(
                reply(&socket).await,
                serde_json::json!({"type":"command","id":1,"action":"play_pause"})
            );
            let _: () = player.call("Seek", &(10_000_000i64,)).await.unwrap();
            assert_eq!(
                reply(&socket).await,
                serde_json::json!({"type":"command","id":1,"action":"seek","position":40000})
            );
            let _: () = player.call("Seek", &(60_000_000i64,)).await.unwrap();
            assert_eq!(
                reply(&socket).await,
                serde_json::json!({"type":"command","id":1,"action":"next"})
            );
            let stale = ObjectPath::try_from("/org/droidloom/track/999").unwrap();
            let _: () = player
                .call("SetPosition", &(stale, 5_000_000i64))
                .await
                .unwrap();
            quiet(&socket).await;
            let _: () = player
                .call("SetPosition", &(track.clone(), 5_000_000i64))
                .await
                .unwrap();
            assert_eq!(
                reply(&socket).await,
                serde_json::json!({"type":"command","id":1,"action":"seek","position":5000})
            );
            let _: () = player.call("Stop", &()).await.unwrap();
            assert_eq!(
                reply(&socket).await,
                serde_json::json!({"type":"command","id":1,"action":"pause"})
            );
            let _: () = root.call("Raise", &()).await.unwrap();
            assert_eq!(
                reply(&socket).await,
                serde_json::json!({"type":"command","id":1,"action":"raise"})
            );

            // A new track gets a new track ID and new artwork.
            let mut next = record(1);
            next["title"] = "Other".into();
            next["media_id"] = "song-2".into();
            frame(&socket, &serde_json::json!({"type":"player","player":next})).await;
            let message = timeout(signals.next()).await.unwrap().unwrap();
            let (_, changed, _): (String, HashMap<String, OwnedValue>, Vec<String>) =
                message.body().deserialize().unwrap();
            let metadata: HashMap<String, OwnedValue> =
                changed["Metadata"].clone().try_into().unwrap();
            assert_ne!(
                ObjectPath::try_from(metadata["mpris:trackid"].clone()).unwrap(),
                track
            );
            assert!(!art.exists(), "old artwork kept");

            // A second session of the same app is an instance.
            frame(
                &socket,
                &serde_json::json!({"type":"player","player":record(2)}),
            )
            .await;
            let instance = "org.mpris.MediaPlayer2.droidloom_test_app.instance2";
            until_name(&client, instance, true).await;

            // An ended session takes its name and artwork with it.
            frame(&socket, &serde_json::json!({"type":"remove","id":1})).await;
            until_name(&client, name, false).await;
            assert_eq!(fs::read_dir(&art_dir).unwrap().count(), 1);

            // Without Android no player stays.
            drop(socket);
            until_name(&client, instance, false).await;
            assert_eq!(fs::read_dir(&art_dir).unwrap().count(), 0);

            // A malformed record ends the connection.
            let socket = Async::<UnixStream>::connect(&path).await.unwrap();
            frame(&socket, &serde_json::json!({"type":"hello","abi":1})).await;
            reply(&socket).await;
            let mut bad = record(3);
            bad["status"] = 3.into();
            frame(&socket, &serde_json::json!({"type":"player","player":bad})).await;
            let mut byte = [0];
            assert_eq!(timeout((&socket).read(&mut byte)).await.unwrap(), 0);
        };
        future::race(
            async {
                bridge.await.unwrap();
                panic!("media bridge stopped");
            },
            checks,
        )
        .await;
    });
}

#[test]
fn bus_names_follow_the_package() {
    let mut r: Record = serde_json::from_value(record(7)).unwrap();
    assert_eq!(
        bus_names(&r),
        [
            "org.mpris.MediaPlayer2.droidloom_test_app",
            "org.mpris.MediaPlayer2.droidloom_test_app.instance7"
        ]
    );
    r.user = 10;
    assert_eq!(
        bus_names(&r)[0],
        "org.mpris.MediaPlayer2.droidloom_test_app_u10"
    );
    for name in bus_names(&r) {
        zbus::names::WellKnownName::try_from(name).unwrap();
    }
}
