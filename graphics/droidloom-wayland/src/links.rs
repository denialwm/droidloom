//! Web links Android opens in the host's browser.
//!
//! `SystemUI` sends one link per connection. The Wayland loop mints an
//! activation token from the click that followed it, so the browser may come
//! to the front, and the desktop portal opens the link: the browser then runs
//! in a scope of its own, not inside Droidloom's service.
use droidloom_denial_ipc::identity::{aid, is_android};
use futures_lite::future;
use std::{
    collections::HashMap,
    fs, io,
    io::Read,
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            fs::{FileTypeExt, PermissionsExt},
            net::{UnixDatagram, UnixListener, UnixStream},
        },
    },
    path::PathBuf,
    time::Duration,
};
use zbus::{
    Connection,
    zvariant::{OwnedObjectPath, Value},
};

const MAX_LINK: usize = 16384;

pub struct Links {
    received: UnixDatagram,
    path: PathBuf,
}

impl Links {
    pub fn start(path: PathBuf) -> io::Result<Self> {
        match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_socket() => fs::remove_file(&path)?,
            Ok(_) => return Err(io::Error::other("links endpoint is not a socket")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        let listener = UnixListener::bind(&path)?;
        // Private host parent and system-only guest mount protect this path.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
        let (received, send) = UnixDatagram::pair()?;
        received.set_nonblocking(true)?;
        std::thread::Builder::new()
            .name("droidloom-links".into())
            .spawn(move || {
                droidloom_cpu_placement::current(droidloom_cpu_placement::Role::Background);
                for stream in listener.incoming() {
                    let link = stream.and_then(|stream| {
                        if !is_android(&stream, aid::SYSTEM)? {
                            return Err(io::ErrorKind::PermissionDenied.into());
                        }
                        read(&stream)
                    });
                    match link {
                        Ok(link) if send.send(link.as_bytes()).is_err() => break,
                        Ok(_) => (),
                        Err(error) => eprintln!("Droidloom link rejected: {error}"),
                    }
                }
            })?;
        Ok(Self { received, path })
    }
    pub fn fd(&self) -> RawFd {
        self.received.as_raw_fd()
    }
    pub fn next(&self) -> Option<String> {
        let mut bytes = [0; MAX_LINK];
        let length = self.received.recv(&mut bytes).ok()?;
        String::from_utf8(bytes[..length].to_vec()).ok()
    }
}

impl Drop for Links {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn read(stream: &UnixStream) -> io::Result<String> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut link = String::new();
    stream.take(MAX_LINK as u64 + 1).read_to_string(&mut link)?;
    valid(&link)
        .then_some(link)
        .ok_or_else(|| io::Error::other("not a web address"))
}

/// Only web addresses reach the host: never its files or its own link handlers.
fn valid(link: &str) -> bool {
    link.len() <= MAX_LINK
        && url::Url::parse(link)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
}

/// Opens `link` in the host's default browser.
pub fn open(link: String, token: Option<String>) {
    let spawned = std::thread::Builder::new()
        .name("droidloom-link".into())
        .spawn(move || {
            droidloom_cpu_placement::current(droidloom_cpu_placement::Role::Background);
            if let Err(error) = future::block_on(portal(&link, token.as_deref())) {
                eprintln!("Droidloom could not open a link in the host's browser: {error}");
            }
        });
    if let Err(error) = spawned {
        eprintln!("Droidloom could not open a link: {error}");
    }
}

async fn portal(link: &str, token: Option<&str>) -> zbus::Result<()> {
    let bus = Connection::session().await?;
    let mut options = HashMap::new();
    if let Some(token) = token {
        options.insert("activation_token", Value::from(token));
    }
    let _: OwnedObjectPath = bus
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.OpenURI"),
            "OpenURI",
            &("", link, options),
        )
        .await?
        .body()
        .deserialize()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn only_web_addresses_are_opened() {
        assert!(valid("https://example.com/a?b=c#d"));
        assert!(valid("http://192.168.1.1"));
        for link in [
            "",
            "example.com",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "tg://resolve?domain=x",
            "https:",
        ] {
            assert!(!valid(link), "{link}");
        }
    }

    #[test]
    fn a_link_reaches_the_wayland_loop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("links.sock");
        let links = Links::start(path.clone()).unwrap();
        assert!(links.next().is_none());
        for link in ["file:///etc/passwd", "https://example.com/"] {
            UnixStream::connect(&path)
                .unwrap()
                .write_all(link.as_bytes())
                .unwrap();
        }
        links.received.set_nonblocking(false).unwrap();
        assert_eq!(links.next().as_deref(), Some("https://example.com/"));
    }
}
