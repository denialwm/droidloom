//! Host KeyMint socket relay for TEE-capable phones.
//!
//! When the host exposes `/run/keymint/worker.sock` (root-only `0600`), the
//! supervisor binds a cell-private relay socket at `<runtime_dir>.keymint.sock`
//! owned by KeyMint's user (Android's `nobody`) with mode `0600`, which
//! `development.rs` bind-mounts at `/dev/socket/droidloom/keymint` before
//! Android init starts. Each accepted connection forwards length-prefixed
//! `kmr-wire` CBOR frames to `/run/keymint/worker.sock` so `/dev/tee0` stays
//! outside the Android cell and only Android's KeyMint HAL can reach the proxy.
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use async_io::Async;
use droidloom_denial_ipc::identity::{AndroidIds, aid};
use futures_lite::future;

use super::host_lock::{self, Watch};
use crate::CellSpec;

/// Host-side KeyMint proxy socket (root:root, 0600).
const HOST_SOCKET: &str = "/run/keymint/worker.sock";

/// Per-cell relay socket placed beside `spec.runtime_dir` so `start_development_cell`
/// still sees a fresh `spec.runtime_dir` path.
pub(crate) fn cell_socket_path(spec: &CellSpec) -> PathBuf {
    spec.runtime_dir.with_extension("keymint.sock")
}
/// Frame bounds matching `kmr-wire` over the host proxy.
const MAX_FRAME_BYTES: usize = 32768;
const IO_TIMEOUT: Duration = Duration::from_secs(15);

fn is_socket(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_socket())
        .unwrap_or(false)
}

fn prepare_listener(path: &Path, owner_uid: Option<u32>) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(path)?;
    if let Some(uid) = owner_uid {
        std::os::unix::fs::chown(path, Some(uid), Some(uid))?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn read_frame(
    stream: &mut UnixStream,
    header_timeout: Option<Duration>,
    body_timeout: Duration,
) -> io::Result<Option<Vec<u8>>> {
    stream.set_read_timeout(header_timeout)?;
    let mut header = [0_u8; 4];
    match stream.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let len = u32::from_le_bytes(header) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid KeyMint frame length {len}"),
        ));
    }
    stream.set_read_timeout(Some(body_timeout))?;
    let mut body = vec![0_u8; len];
    stream.read_exact(&mut body)?;
    Ok(Some(body))
}

fn write_frame(stream: &mut UnixStream, body: &[u8]) -> io::Result<()> {
    let len = u32::try_from(body.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame too large"))?;
    stream.write_all(&len.to_le_bytes())?;
    stream.write_all(body)?;
    Ok(())
}

/// `[MODULE_HASH_ALREADY_SET, []]`, KeyMint's refusal of a second list of
/// Android's modules, and `[OK, [[SetAdditionalAttestationInfo, []]]]`.
const MODULE_HASH_REFUSED: &[u8] = &[0x82, 0x38, 0x55, 0x80];
const MODULE_HASH_ACCEPTED: &[u8] = &[0x82, 0x00, 0x81, 0x82, 0x18, 0x91, 0x80];

/// Keystore names Android's modules to KeyMint once per start and aborts when
/// it is refused. The phone's KeyMint takes one list until the phone restarts,
/// but Android restarts without the phone: an update that changes the modules
/// would leave it starting over for ever. Only attestations name the list, and
/// theirs stays the first one until the phone restarts.
fn accept_module_hash(response: Vec<u8>) -> Vec<u8> {
    if response != MODULE_HASH_REFUSED {
        return response;
    }
    eprintln!(
        "keymint relay: the phone keeps its first list of Android's modules until it restarts"
    );
    MODULE_HASH_ACCEPTED.to_vec()
}

fn forward_connection(mut cell: UnixStream, host_socket: &Path) -> io::Result<()> {
    cell.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut host = UnixStream::connect(host_socket)?;
    host.set_write_timeout(Some(IO_TIMEOUT))?;

    loop {
        // Wait indefinitely between requests so idle persistent connections
        // stay open, while still bounding mid-frame reads and host replies.
        let Some(request) = read_frame(&mut cell, None, IO_TIMEOUT)? else {
            return Ok(());
        };
        write_frame(&mut host, &request)?;
        let Some(response) = read_frame(&mut host, Some(IO_TIMEOUT), IO_TIMEOUT)? else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "host KeyMint closed before replying",
            ));
        };
        write_frame(&mut cell, &accept_module_hash(response))?;
    }
}

fn start_with_paths(
    cell_socket: PathBuf,
    host_socket: PathBuf,
    owner_uid: Option<u32>,
) -> Option<Watch> {
    if !is_socket(&host_socket) {
        return None;
    }
    let listener = match prepare_listener(&cell_socket, owner_uid) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("keymint relay unavailable: {error}");
            return None;
        }
    };
    let cleanup_path = cell_socket.clone();
    host_lock::spawn("keymint-relay", move |stop| async move {
        let Ok(listener) = Async::new(listener) else {
            let _ = fs::remove_file(&cleanup_path);
            return;
        };
        loop {
            let accepted = future::or(
                async {
                    let _ = stop.readable().await;
                    None
                },
                async { Some(listener.accept().await) },
            )
            .await;
            let Some(result) = accepted else {
                break;
            };
            match result {
                Ok((stream, _)) => {
                    let Ok(std_stream) = stream.into_inner() else {
                        continue;
                    };
                    let _ = std_stream.set_nonblocking(false);
                    let target = host_socket.clone();
                    let _ = thread::Builder::new()
                        .name("keymint-client".into())
                        .spawn(move || {
                            if let Err(error) = forward_connection(std_stream, &target) {
                                eprintln!("keymint relay connection ended: {error}");
                            }
                        });
                }
                Err(error) => {
                    eprintln!("keymint relay accept failed: {error}");
                    break;
                }
            }
        }
        let _ = fs::remove_file(&cleanup_path);
    })
}

/// Starts the per-cell KeyMint relay before Android starts, when the host
/// provides `/run/keymint/worker.sock`.
pub(super) fn start(spec: &CellSpec) -> Option<Watch> {
    start_with_paths(
        cell_socket_path(spec),
        PathBuf::from(HOST_SOCKET),
        Some(AndroidIds::of_cell().host(aid::NOBODY)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relays_length_prefixed_frames_and_cleans_up_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let host_path = dir.path().join("host.sock");
        let cell_path = dir.path().join("cell.sock");

        let host_listener = UnixListener::bind(&host_path).unwrap();
        let host_thread = thread::spawn(move || {
            let (mut conn, _) = host_listener.accept().unwrap();
            for expected in [&b"ping"[..], &b"again"[..]] {
                let req = read_frame(&mut conn, Some(IO_TIMEOUT), IO_TIMEOUT)
                    .unwrap()
                    .unwrap();
                assert_eq!(req, expected);
                write_frame(&mut conn, b"pong").unwrap();
            }
        });

        let watch = start_with_paths(cell_path.clone(), host_path.clone(), None).unwrap();
        let mut client = UnixStream::connect(&cell_path).unwrap();
        for payload in [&b"ping"[..], &b"again"[..]] {
            write_frame(&mut client, payload).unwrap();
            let rsp = read_frame(&mut client, Some(IO_TIMEOUT), IO_TIMEOUT)
                .unwrap()
                .unwrap();
            assert_eq!(rsp, b"pong");
        }
        drop(client);

        host_thread.join().unwrap();
        drop(watch);
        assert!(!cell_path.exists());
    }

    #[test]
    fn a_second_module_list_is_accepted_and_other_answers_pass() {
        assert_eq!(
            accept_module_hash(MODULE_HASH_REFUSED.to_vec()),
            MODULE_HASH_ACCEPTED
        );
        for answer in [MODULE_HASH_ACCEPTED, &[0x82, 0x38, 0x25, 0x80], b"pong"] {
            assert_eq!(accept_module_hash(answer.to_vec()), answer);
        }
    }

    #[test]
    fn returns_none_when_host_socket_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let watch = start_with_paths(
            dir.path().join("cell.sock"),
            dir.path().join("missing.sock"),
            None,
        );
        assert!(watch.is_none());
    }
}
