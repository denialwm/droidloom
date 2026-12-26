//! Bridges Android `UnifiedPush` distributor requests over `push.sock` to the
//! host session's `UnifiedPush` v2 distributor (`org.unifiedpush.Distributor2`).
//! No work runs on the Wayland render loop.

use async_channel::{Receiver, Sender};
use async_io::Async;
use droidloom_denial_ipc::identity::{AndroidIds, aid};
use futures_lite::{
    future,
    io::{AsyncReadExt, AsyncWriteExt},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    fs, io,
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    time::Duration,
};
use zbus::{
    Connection,
    connection::Builder,
    fdo::DBusProxy,
    zvariant::{OwnedValue, Value},
};

const ABI: u32 = 1;
const MAX_FRAME: usize = 65_536;
const MAX_QUEUED_EVENTS: usize = 64;

const CONNECTOR_SERVICE: &str = "org.droidloom.UnifiedPush";
const CONNECTOR_PATH: &str = "/org/unifiedpush/Connector";
const DISTRIBUTOR_PREFIX: &str = "org.unifiedpush.Distributor.";
const PREFERRED_DISTRIBUTOR: &str = "org.unifiedpush.Distributor.phonewave";
const DISTRIBUTOR_PATH: &str = "/org/unifiedpush/Distributor";
const DISTRIBUTOR_INTERFACE: &str = "org.unifiedpush.Distributor2";

type BridgeResult<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Background bridge serving `push.sock` for Android's `UnifiedPushBridge`.
pub struct Bridge {
    stop: UnixStream,
    path: PathBuf,
}

impl Bridge {
    /// Starts the background `UnifiedPush` bridge thread listening on `path`.
    pub fn start(path: PathBuf) -> io::Result<Self> {
        match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_socket() => fs::remove_file(&path)?,
            Ok(_) => return Err(io::Error::other("push endpoint is not a socket")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        let listener = Async::new(UnixListener::bind(&path)?)?;
        // Private host parent and system-only guest mount protect this path.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
        let (stop, stopped) = UnixStream::pair()?;
        let stopped = Async::new(stopped)?;
        std::thread::Builder::new()
            .name("droidloom-push".into())
            .spawn(move || {
                droidloom_cpu_placement::current(droidloom_cpu_placement::Role::Background);
                future::block_on(async move {
                    let framework = || AndroidIds::of_cell().host(aid::SYSTEM);
                    loop {
                        let result = future::race(run(&listener, None, framework), async {
                            let mut b = [0];
                            let _ = (&stopped).read(&mut b).await;
                            Ok(())
                        })
                        .await;
                        match result {
                            Ok(()) => break,
                            Err(error) => {
                                eprintln!("Droidloom push bridge disconnected ({error}); retrying");
                            }
                        }
                        let stop_now = future::race(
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
                        if stop_now {
                            break;
                        }
                    }
                });
            })?;
        eprintln!("DROIDLOOM_PUSH_ABI={ABI};");
        Ok(Self { stop, path })
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.stop.shutdown(std::net::Shutdown::Both);
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum GuestFrame {
    Hello {
        abi: u32,
    },
    Register {
        token: String,
        #[serde(default)]
        description: String,
        #[serde(default)]
        vapid: Option<String>,
    },
    Unregister {
        token: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HostFrame {
    Hello {
        abi: u32,
    },
    NewEndpoint {
        token: String,
        endpoint: String,
    },
    RegisterFailed {
        token: String,
        reason: String,
    },
    Message {
        token: String,
        #[serde(default)]
        id: String,
        payload_hex: String,
    },
    Unregistered {
        token: String,
    },
}

struct ConnectorObject {
    outbound: Sender<HostFrame>,
}

#[zbus::interface(name = "org.unifiedpush.Connector2")]
impl ConnectorObject {
    async fn new_endpoint(&self, args: HashMap<String, OwnedValue>) -> HashMap<String, OwnedValue> {
        if let (Some(token), Some(endpoint)) =
            (dict_string(&args, "token"), dict_string(&args, "endpoint"))
        {
            let _ = self
                .outbound
                .send(HostFrame::NewEndpoint { token, endpoint })
                .await;
        }
        HashMap::new()
    }

    async fn message(&self, args: HashMap<String, OwnedValue>) -> HashMap<String, OwnedValue> {
        if let Some(token) = dict_string(&args, "token") {
            let payload = args
                .get("message")
                .and_then(|v| v.try_clone().ok())
                .and_then(|v| Vec::<u8>::try_from(v).ok())
                .unwrap_or_default();
            let id = dict_string(&args, "id").unwrap_or_default();
            let _ = self
                .outbound
                .send(HostFrame::Message {
                    token,
                    id,
                    payload_hex: hex::encode(payload),
                })
                .await;
        }
        HashMap::new()
    }

    async fn unregistered(&self, args: HashMap<String, OwnedValue>) -> HashMap<String, OwnedValue> {
        if let Some(token) = dict_string(&args, "token") {
            let _ = self.outbound.send(HostFrame::Unregistered { token }).await;
        }
        HashMap::new()
    }
}

fn dict_string(map: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| String::try_from(v).ok())
}

async fn run(
    listener: &Async<UnixListener>,
    bus_address: Option<&str>,
    peer_uid: impl Fn() -> u32,
) -> BridgeResult<()> {
    let (out_tx, out_rx) = async_channel::bounded::<HostFrame>(MAX_QUEUED_EVENTS);
    let builder = match bus_address {
        Some(addr) => Builder::address(addr)?,
        None => Builder::session()?,
    };
    let conn = builder
        .serve_at(
            CONNECTOR_PATH,
            ConnectorObject {
                outbound: out_tx.clone(),
            },
        )?
        .name(CONNECTOR_SERVICE)?
        .build()
        .await?;

    let mut pending: VecDeque<HostFrame> = VecDeque::new();
    loop {
        enum Wait {
            Accepted(io::Result<(Async<UnixStream>, std::os::unix::net::SocketAddr)>),
            Queued(Result<HostFrame, async_channel::RecvError>),
        }
        let next = future::race(async { Wait::Accepted(listener.accept().await) }, async {
            Wait::Queued(out_rx.recv().await)
        })
        .await;
        match next {
            Wait::Queued(Ok(frame)) => {
                while pending.len() >= MAX_QUEUED_EVENTS {
                    pending.pop_front();
                }
                pending.push_back(frame);
            }
            Wait::Queued(Err(_)) => return Ok(()),
            Wait::Accepted(Ok((stream, _))) => {
                if !crate::notifications::authenticated_peer(stream.get_ref(), peer_uid())? {
                    continue;
                }
                if let Err(error) =
                    serve_client(stream, &conn, &out_tx, &out_rx, &mut pending).await
                {
                    eprintln!("Droidloom push client closed: {error}");
                }
            }
            Wait::Accepted(Err(error)) => return Err(Box::new(error)),
        }
    }
}

async fn serve_client(
    mut stream: Async<UnixStream>,
    conn: &Connection,
    out_tx: &Sender<HostFrame>,
    out_rx: &Receiver<HostFrame>,
    pending: &mut VecDeque<HostFrame>,
) -> BridgeResult<()> {
    let hello = read_guest_frame(&mut stream).await?;
    if !matches!(hello, GuestFrame::Hello { abi } if abi == ABI) {
        return Err("unexpected UnifiedPush guest ABI".into());
    }
    write_host_frame(&mut stream, &HostFrame::Hello { abi: ABI }).await?;

    while let Some(frame) = pending.pop_front() {
        write_host_frame(&mut stream, &frame).await?;
    }

    enum Step {
        GuestHeader(io::Result<()>),
        HostEvent(Result<HostFrame, async_channel::RecvError>),
    }

    loop {
        // Read guest frames concurrently with flushing outbound Connector2 callbacks.
        // We race on a 4-byte header read vs outbound channel reception.
        let mut header = [0u8; 4];
        let step = future::race(
            async { Step::GuestHeader(stream.read_exact(&mut header).await) },
            async { Step::HostEvent(out_rx.recv().await) },
        )
        .await;
        match step {
            Step::GuestHeader(Ok(())) => {
                let len = u32::from_be_bytes(header) as usize;
                if len == 0 || len > MAX_FRAME {
                    return Err("invalid guest push frame size".into());
                }
                let mut payload = vec![0u8; len];
                stream.read_exact(&mut payload).await?;
                let frame: GuestFrame = serde_json::from_slice(&payload)?;
                handle_guest_frame(conn, out_tx, frame).await;
            }
            Step::GuestHeader(Err(err)) => return Err(Box::new(err)),
            Step::HostEvent(Ok(frame)) => {
                write_host_frame(&mut stream, &frame).await?;
            }
            Step::HostEvent(Err(_)) => return Ok(()),
        }
    }
}

async fn handle_guest_frame(conn: &Connection, out_tx: &Sender<HostFrame>, frame: GuestFrame) {
    match frame {
        GuestFrame::Hello { .. } => {}
        GuestFrame::Register {
            token,
            description,
            vapid,
        } => {
            let Some(distributor) = discover_distributor(conn).await else {
                let _ = out_tx
                    .send(HostFrame::RegisterFailed {
                        token,
                        reason: "ACTION_REQUIRED".into(),
                    })
                    .await;
                return;
            };
            let mut args: HashMap<&str, Value<'_>> = HashMap::with_capacity(4);
            args.insert("service", Value::from(CONNECTOR_SERVICE));
            args.insert("token", Value::from(token.as_str()));
            if !description.is_empty() {
                args.insert("description", Value::from(description.as_str()));
            }
            if let Some(ref key) = vapid
                && !key.is_empty()
            {
                args.insert("vapid", Value::from(key.as_str()));
            }
            match conn
                .call_method(
                    Some(distributor.as_str()),
                    DISTRIBUTOR_PATH,
                    Some(DISTRIBUTOR_INTERFACE),
                    "Register",
                    &(args,),
                )
                .await
            {
                Ok(reply) => {
                    let body: HashMap<String, OwnedValue> =
                        reply.body().deserialize().unwrap_or_default();
                    let success = dict_string(&body, "success").unwrap_or_default();
                    if success != "REGISTRATION_SUCCEEDED" {
                        let reason = dict_string(&body, "reason")
                            .filter(|r| !r.is_empty())
                            .unwrap_or_else(|| "INTERNAL_ERROR".into());
                        let _ = out_tx
                            .send(HostFrame::RegisterFailed { token, reason })
                            .await;
                    }
                }
                Err(_) => {
                    let _ = out_tx
                        .send(HostFrame::RegisterFailed {
                            token,
                            reason: "INTERNAL_ERROR".into(),
                        })
                        .await;
                }
            }
        }
        GuestFrame::Unregister { token } => {
            let Some(distributor) = discover_distributor(conn).await else {
                return;
            };
            let mut args: HashMap<&str, Value<'_>> = HashMap::with_capacity(1);
            args.insert("token", Value::from(token.as_str()));
            let _ = conn
                .call_method(
                    Some(distributor.as_str()),
                    DISTRIBUTOR_PATH,
                    Some(DISTRIBUTOR_INTERFACE),
                    "Unregister",
                    &(args,),
                )
                .await;
        }
    }
}

async fn discover_distributor(conn: &Connection) -> Option<String> {
    let dbus = DBusProxy::new(conn).await.ok()?;
    let mut candidates = Vec::new();
    if let Ok(names) = dbus.list_names().await {
        for name in names {
            let s = name.as_str();
            if s.starts_with(DISTRIBUTOR_PREFIX) {
                candidates.push(s.to_owned());
            }
        }
    }
    if let Ok(names) = dbus.list_activatable_names().await {
        for name in names {
            let s = name.as_str();
            if s.starts_with(DISTRIBUTOR_PREFIX) && !candidates.iter().any(|c| c == s) {
                candidates.push(s.to_owned());
            }
        }
    }
    select_distributor(&candidates)
}

fn select_distributor(candidates: &[String]) -> Option<String> {
    if candidates.iter().any(|c| c == PREFERRED_DISTRIBUTOR) {
        return Some(PREFERRED_DISTRIBUTOR.to_owned());
    }
    candidates.first().cloned()
}

async fn read_guest_frame(stream: &mut Async<UnixStream>) -> BridgeResult<GuestFrame> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).await?;
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err("invalid guest push frame length".into());
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(serde_json::from_slice(&buf)?)
}

async fn write_host_frame(stream: &mut Async<UnixStream>, frame: &HostFrame) -> BridgeResult<()> {
    let bytes = serde_json::to_vec(frame)?;
    let len = u32::try_from(bytes.len())?;
    stream.write_all(&len.to_be_bytes()).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::{Command, Stdio};

    #[test]
    fn prefers_phonewave_distributor() {
        let list = vec![
            "org.unifiedpush.Distributor.other".to_owned(),
            PREFERRED_DISTRIBUTOR.to_owned(),
        ];
        assert_eq!(
            select_distributor(&list).as_deref(),
            Some(PREFERRED_DISTRIBUTOR)
        );
        assert_eq!(
            select_distributor(&["org.unifiedpush.Distributor.custom".to_owned()]).as_deref(),
            Some("org.unifiedpush.Distributor.custom")
        );
        assert_eq!(select_distributor(&[]), None);
    }

    struct MockDistributor;

    #[zbus::interface(name = "org.unifiedpush.Distributor2")]
    impl MockDistributor {
        async fn register(
            &self,
            args: HashMap<String, OwnedValue>,
            #[zbus(connection)] conn: &Connection,
        ) -> HashMap<String, OwnedValue> {
            let service = dict_string(&args, "service").unwrap_or_default();
            let token = dict_string(&args, "token").unwrap_or_default();
            // As phonewave-pushd does: answer Register first, then send the
            // endpoint and messages once the push server has answered.
            let conn = conn.clone();
            std::thread::spawn(move || {
                future::block_on(async move {
                    async_io::Timer::after(Duration::from_millis(50)).await;
                    let mut ep: HashMap<&str, Value<'_>> = HashMap::new();
                    ep.insert("token", Value::from(token.as_str()));
                    ep.insert("endpoint", Value::from("https://push.test/wpush/1"));
                    let _ = conn
                        .call_method(
                            Some(service.as_str()),
                            CONNECTOR_PATH,
                            Some("org.unifiedpush.Connector2"),
                            "NewEndpoint",
                            &(ep,),
                        )
                        .await;
                    let mut msg: HashMap<&str, Value<'_>> = HashMap::new();
                    msg.insert("token", Value::from(token.as_str()));
                    msg.insert("message", Value::from(b"android-push".as_slice()));
                    msg.insert("id", Value::from("m-1"));
                    let _ = conn
                        .call_method(
                            Some(service.as_str()),
                            CONNECTOR_PATH,
                            Some("org.unifiedpush.Connector2"),
                            "Message",
                            &(msg,),
                        )
                        .await;
                });
            });
            let mut res = HashMap::new();
            res.insert(
                "success".into(),
                OwnedValue::try_from(Value::from("REGISTRATION_SUCCEEDED")).unwrap(),
            );
            res
        }

        async fn unregister(
            &self,
            args: HashMap<String, OwnedValue>,
            #[zbus(connection)] conn: &Connection,
        ) -> HashMap<String, OwnedValue> {
            let token = dict_string(&args, "token").unwrap_or_default();
            let mut un: HashMap<&str, Value<'_>> = HashMap::new();
            un.insert("token", Value::from(token.as_str()));
            let _ = conn
                .call_method(
                    Some(CONNECTOR_SERVICE),
                    CONNECTOR_PATH,
                    Some("org.unifiedpush.Connector2"),
                    "Unregistered",
                    &(un,),
                )
                .await;
            HashMap::new()
        }
    }

    fn send_sync(stream: &mut UnixStream, value: &serde_json::Value) {
        let bytes = serde_json::to_vec(value).unwrap();
        let len = u32::try_from(bytes.len()).unwrap();
        stream.write_all(&len.to_be_bytes()).unwrap();
        stream.write_all(&bytes).unwrap();
        stream.flush().unwrap();
    }

    fn recv_sync(stream: &mut UnixStream) -> HostFrame {
        let mut header = [0u8; 4];
        stream.read_exact(&mut header).unwrap();
        let len = u32::from_be_bytes(header) as usize;
        let mut buf = vec![0u8; len];
        stream.read_exact(&mut buf).unwrap();
        serde_json::from_slice(&buf).unwrap()
    }

    #[test]
    fn roundtrips_android_push_over_private_dbus() {
        let Ok(mut bus_proc) = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return;
        };
        let mut stdout = BufReader::new(bus_proc.stdout.take().unwrap());
        let mut bus_addr = String::new();
        stdout.read_line(&mut bus_addr).unwrap();
        let bus_addr = bus_addr.trim().to_owned();

        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("push.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let (stop_tx, stop_rx) = async_channel::bounded::<()>(1);
        let addr_dist = bus_addr.clone();
        let dist_thread = std::thread::spawn(move || {
            future::block_on(async move {
                let _conn = Builder::address(addr_dist.as_str())
                    .unwrap()
                    .serve_at(DISTRIBUTOR_PATH, MockDistributor)
                    .unwrap()
                    .name(PREFERRED_DISTRIBUTOR)
                    .unwrap()
                    .build()
                    .await
                    .unwrap();
                let _ = stop_rx.recv().await;
            });
        });

        let (stop_bridge_tx, stop_bridge_rx) = async_channel::bounded::<()>(1);
        let addr_bridge = bus_addr.clone();
        let bridge_thread = std::thread::spawn(move || {
            future::block_on(async move {
                let async_listener = Async::new(listener).unwrap();
                // SAFETY: credential query has no side effects.
                let own = unsafe { libc::geteuid() };
                let _ = future::race(run(&async_listener, Some(&addr_bridge), || own), async {
                    let _ = stop_bridge_rx.recv().await;
                    Ok(())
                })
                .await;
            });
        });

        // Give the mock distributor and bridge a brief moment to claim bus names.
        std::thread::sleep(Duration::from_millis(150));

        let mut client = UnixStream::connect(&sock_path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        send_sync(&mut client, &serde_json::json!({"type": "hello", "abi": 1}));
        assert_eq!(recv_sync(&mut client), HostFrame::Hello { abi: 1 });

        send_sync(
            &mut client,
            &serde_json::json!({
                "type": "register",
                "token": "android-tok-1",
                "description": "Element (Android)"
            }),
        );
        assert_eq!(
            recv_sync(&mut client),
            HostFrame::NewEndpoint {
                token: "android-tok-1".into(),
                endpoint: "https://push.test/wpush/1".into(),
            }
        );
        assert_eq!(
            recv_sync(&mut client),
            HostFrame::Message {
                token: "android-tok-1".into(),
                id: "m-1".into(),
                payload_hex: hex::encode(b"android-push"),
            }
        );

        send_sync(
            &mut client,
            &serde_json::json!({
                "type": "unregister",
                "token": "android-tok-1"
            }),
        );
        assert_eq!(
            recv_sync(&mut client),
            HostFrame::Unregistered {
                token: "android-tok-1".into(),
            }
        );

        drop(client);
        let _ = stop_bridge_tx.send_blocking(());
        let _ = stop_tx.send_blocking(());
        bridge_thread.join().unwrap();
        dist_thread.join().unwrap();
        let _ = bus_proc.kill();
        let _ = bus_proc.wait();
    }
}
