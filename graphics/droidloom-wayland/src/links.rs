//! What Android opens in the host's apps: web links and contacts.
//!
//! `SystemUI` sends one web link per connection, and the contacts provider a
//! contact to show or a vCard to add. The Wayland loop mints an activation
//! token from the click that followed it, so the host's app may come to the
//! front, and the desktop portal opens it: the app then runs in a scope of its
//! own, not inside Droidloom's service.
//!
//! A contact opens as a vCard file in the user's vCard app. Android names one
//! by its identifier, and only the contacts it may see
//! ([`droidloom_host_contacts`]) open. A new one is saved only if the user
//! saves it there.
use droidloom_denial_ipc::identity::{aid, is_android};
use futures_lite::future;
use std::{
    collections::HashMap,
    fs, io,
    io::{Read, Write},
    os::{
        fd::{AsFd, AsRawFd, RawFd},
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
    zvariant::{Fd, OwnedObjectPath, Value},
};

const MAX_LINK: usize = 16384;
/// Before the identifier of a contact to show.
const CONTACT: &str = "contact:";
const VCARD: &str = "BEGIN:VCARD\r\n";
/// What Android may say about a contact. Not a picture, for one: the host's
/// contacts app may read it from any file the card names.
const PROPERTIES: [&str; 13] = [
    "VERSION",
    "N",
    "FN",
    "NICKNAME",
    "TEL",
    "EMAIL",
    "ADR",
    "ORG",
    "TITLE",
    "URL",
    "BDAY",
    "NOTE",
    "X-PHONETIC-LAST-NAME",
];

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
        .ok_or_else(|| io::Error::other("neither a web address nor a contact"))
}

/// Only web addresses and contacts reach the host: never its files or its own
/// link handlers.
fn valid(link: &str) -> bool {
    link.len() <= MAX_LINK
        && (link.starts_with(VCARD)
            || link
                .strip_prefix(CONTACT)
                .is_some_and(|uid| !uid.is_empty())
            || url::Url::parse(link)
                .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host()))
}

/// Opens `link` in the host's default browser, or its vCard app.
pub fn open(link: String, token: Option<String>) {
    let spawned = std::thread::Builder::new()
        .name("droidloom-link".into())
        .spawn(move || {
            droidloom_cpu_placement::current(droidloom_cpu_placement::Role::Background);
            let opened = match vcard(&link) {
                None => future::block_on(portal(&link, token.as_deref()))
                    .map_err(|error| format!("a link in the host's browser: {error}")),
                Some(card) => card
                    .and_then(|card| save(&card))
                    .and_then(|file| {
                        future::block_on(portal_file(&file, token.as_deref()))
                            .map_err(io::Error::other)
                    })
                    .map_err(|error| format!("a contact in the host's vCard app: {error}")),
            };
            if let Err(error) = opened {
                eprintln!("Droidloom could not open {error}");
            }
        });
    if let Err(error) = spawned {
        eprintln!("Droidloom could not open a link: {error}");
    }
}

/// The vCard to open for `link`, unless it is a web link.
fn vcard(link: &str) -> Option<io::Result<String>> {
    if link.starts_with(VCARD) {
        return Some(Ok(from_android(link)));
    }
    let uid = link.strip_prefix(CONTACT)?;
    let card = droidloom_host_contacts::folder()
        .and_then(|folder| droidloom_host_contacts::find(&folder, uid));
    Some(
        card.map(|card| card.text)
            .ok_or_else(|| io::Error::other("the host no longer has it")),
    )
}

/// The first card of `text`, with `PROPERTIES` only.
fn from_android(text: &str) -> String {
    let mut card = String::from(VCARD);
    let mut kept = false;
    for line in text[VCARD.len()..].split("\r\n") {
        if line.eq_ignore_ascii_case("END:VCARD") {
            break;
        }
        // A folded line goes with the one before it.
        if !line.starts_with([' ', '\t']) {
            let name = line.split([':', ';']).next().unwrap_or_default();
            kept = PROPERTIES
                .iter()
                .any(|known| name.eq_ignore_ascii_case(known));
        }
        // Some readers end a line at any of these.
        if kept && !line.contains(['\r', '\n']) {
            card.push_str(line);
            card.push_str("\r\n");
        }
    }
    card + "END:VCARD\r\n"
}

/// Keeps the vCard for the app that opens it: only the last one, in the user's
/// runtime folder, which goes with the session.
fn save(card: &str) -> io::Result<fs::File> {
    let folder = std::env::var_os("XDG_RUNTIME_DIR")
        .map(|folder| PathBuf::from(folder).join("droidloom"))
        .ok_or_else(|| io::Error::other("no runtime folder"))?;
    let mut file = tempfile::Builder::new().tempfile_in(&folder)?;
    file.write_all(card.as_bytes())?;
    let path = folder.join("contact.vcf");
    file.persist(&path)?;
    fs::File::open(path)
}

fn options(token: Option<&str>) -> HashMap<&'static str, Value<'_>> {
    token
        .map(|token| ("activation_token", Value::from(token)))
        .into_iter()
        .collect()
}

async fn portal(link: &str, token: Option<&str>) -> zbus::Result<()> {
    ask_portal("OpenURI", &("", link, options(token))).await
}

async fn portal_file(file: &fs::File, token: Option<&str>) -> zbus::Result<()> {
    ask_portal("OpenFile", &("", Fd::from(file.as_fd()), options(token))).await
}

async fn ask_portal(
    method: &str,
    body: &(impl serde::Serialize + zbus::zvariant::DynamicType),
) -> zbus::Result<()> {
    let _: OwnedObjectPath = Connection::session()
        .await?
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.OpenURI"),
            method,
            body,
        )
        .await?
        .body()
        .deserialize()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn contacts_are_told_from_web_links() {
        assert!(valid("contact:urn:uuid:4fbe8971"));
        assert!(!valid("contact:"));
        let card = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\nEND:VCARD\r\n";
        assert!(valid(card));
        assert_eq!(vcard(card).unwrap().unwrap(), card);
        assert!(vcard("https://example.com/contact:").is_none());
    }

    #[test]
    fn a_card_from_android_names_no_file() {
        let sent = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\nPHOTO;VALUE=uri:file:///home/a\r\n b.png\r\n\
            NOTE:one\r\n two\r\nTEL:1\nPHOTO:file:///x\r\nitem1.PHOTO:file:///x\r\nTEL;CELL:2\r\nEND:VCARD\r\n\
            BEGIN:VCARD\r\nFN:Eve\r\nEND:VCARD\r\n";
        assert_eq!(
            vcard(sent).unwrap().unwrap(),
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\nNOTE:one\r\n two\r\nTEL;CELL:2\r\nEND:VCARD\r\n"
        );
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
