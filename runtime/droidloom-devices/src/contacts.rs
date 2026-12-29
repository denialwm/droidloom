//! The user's contacts for Android's contacts provider.
//!
//! The provider gets every contact Android may see when it connects, and all
//! of them again after one changed on the host; it compares them with what it
//! has. Android sends nothing: it cannot change a contact here. The folder is
//! followed with inotify, and so is its parent, for the folder being made or
//! removed.

use std::ffi::{CString, OsStr};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Duration;

use droidloom_denial_ipc::SeqPacket;
use droidloom_device_protocol::{MAX_CARD_TEXT, MAX_CARD_UID, Message};
use droidloom_host_contacts::{Card, cards, folder, folders};

/// A sync writes many cards in a row; changes this close together make one.
const SETTLE: Duration = Duration::from_millis(500);
const CARD_EVENTS: u32 = libc::IN_CLOSE_WRITE
    | libc::IN_MOVED_TO
    | libc::IN_MOVED_FROM
    | libc::IN_DELETE
    | libc::IN_CREATE
    | libc::IN_ONLYDIR;
/// In the parent: the folder itself coming and going.
const PARENT_EVENTS: u32 =
    libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_MOVED_FROM | libc::IN_DELETE | libc::IN_ONLYDIR;
/// The fixed part of a `struct inotify_event`, before its name.
const EVENT_HEADER: usize = 16;

/// Serves one Android connection until it closes.
pub fn serve(socket: &SeqPacket) -> io::Result<()> {
    let folder = folder().ok_or_else(|| io::Error::other("no home folder for contacts"))?;
    follow(socket, &folder)
}

fn follow(socket: &SeqPacket, folder: &Path) -> io::Result<()> {
    let mut sent = None;
    loop {
        // Before reading, so a change made meanwhile is not missed.
        let watch = Watch::new(folder)?;
        let cards = cards(folder);
        let mut hasher = DefaultHasher::new();
        cards.hash(&mut hasher);
        let now = Some(hasher.finish());
        if sent != now {
            send(socket, &cards)?;
            sent = now;
        }
        drop(cards);
        if !watch.changed(socket)? {
            return Ok(());
        }
    }
}

fn send(socket: &SeqPacket, cards: &[Card]) -> io::Result<()> {
    let send = |message: Message| {
        socket
            .send_record(&message.encode(), &[])
            .map_err(io::Error::other)
    };
    for card in cards {
        if card.uid.len() > MAX_CARD_UID {
            continue;
        }
        send(Message::ContactsCard(card.uid.clone()))?;
        for text in card.text.as_bytes().chunks(MAX_CARD_TEXT) {
            send(Message::ContactsText(text.to_vec()))?;
        }
    }
    send(Message::ContactsEnd)
}

/// The folder, its collections and its parent, as they are now.
struct Watch<'a> {
    inotify: OwnedFd,
    folder: &'a Path,
    parent: Option<i32>,
}

impl<'a> Watch<'a> {
    fn new(folder: &'a Path) -> io::Result<Self> {
        // SAFETY: inotify_init1 takes flags only and returns a new descriptor.
        let raw = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a fresh descriptor nothing else owns.
        let inotify = unsafe { OwnedFd::from_raw_fd(raw) };
        let parent = folder
            .parent()
            .and_then(|parent| add(&inotify, parent, PARENT_EVENTS).ok());
        for folder in folders(folder) {
            // One removed meanwhile shows in its parent.
            let _ = add(&inotify, &folder, CARD_EVENTS);
        }
        Ok(Self {
            inotify,
            folder,
            parent,
        })
    }

    /// Waits for a change and for the ones that follow it. False when Android
    /// closed the connection.
    fn changed(&self, socket: &SeqPacket) -> io::Result<bool> {
        let mut changed = false;
        loop {
            match wait(&self.inotify, socket, changed.then_some(SETTLE))? {
                Woke::Folder => changed |= self.read()?,
                Woke::Settled => return Ok(true),
                Woke::Closed => return Ok(false),
            }
        }
    }

    /// Reads the events queued now; whether one is about the contacts.
    fn read(&self) -> io::Result<bool> {
        let mut buffer = [0u8; 4096];
        // SAFETY: read writes at most buffer.len() bytes into buffer.
        let length = unsafe {
            libc::read(
                self.inotify.as_raw_fd(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        };
        let Ok(length) = usize::try_from(length) else {
            let error = io::Error::last_os_error();
            return match error.kind() {
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Ok(false),
                _ => Err(error),
            };
        };
        let mut changed = false;
        let mut events = &buffer[..length];
        while events.len() >= EVENT_HEADER {
            let field = |at: usize| events[at..at + 4].try_into().expect("four bytes");
            let watch = i32::from_ne_bytes(field(0));
            let size = u32::from_ne_bytes(field(12)) as usize;
            let name = events
                .get(EVENT_HEADER..EVENT_HEADER + size)
                .unwrap_or_default();
            let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
            events = events.get(EVENT_HEADER + size..).unwrap_or_default();
            // The parent is the user's data folder, where every app writes.
            changed |= Some(watch) != self.parent
                || Some(OsStr::from_bytes(name)) == self.folder.file_name();
        }
        Ok(changed)
    }
}

enum Woke {
    Folder,
    Settled,
    Closed,
}

fn wait(inotify: &OwnedFd, socket: &SeqPacket, settle: Option<Duration>) -> io::Result<Woke> {
    let mut fds = [inotify.as_raw_fd(), socket.as_fd().as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    let timeout = settle.map_or(-1, |settle| {
        libc::c_int::try_from(settle.as_millis()).unwrap_or(libc::c_int::MAX)
    });
    loop {
        // SAFETY: two valid pollfds.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        // Android never sends here, so anything on its side is the end.
        return Ok(if fds[1].revents != 0 {
            Woke::Closed
        } else if fds[0].revents != 0 {
            Woke::Folder
        } else {
            Woke::Settled
        });
    }
}

fn add(inotify: &OwnedFd, folder: &Path, events: u32) -> io::Result<i32> {
    let folder = CString::new(folder.as_os_str().as_bytes())?;
    // SAFETY: a NUL-terminated string that outlives the call.
    let watch = unsafe { libc::inotify_add_watch(inotify.as_raw_fd(), folder.as_ptr(), events) };
    if watch < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(watch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use droidloom_device_protocol::MAX_RECORD;
    use std::fs;

    /// One set of contacts, as the provider reads it.
    fn receive(socket: &SeqPacket) -> Vec<(String, Vec<u8>)> {
        socket
            .set_io_timeout(Duration::from_secs(10))
            .expect("a timeout");
        let mut bytes = vec![0; MAX_RECORD];
        let mut contacts: Vec<(String, Vec<u8>)> = Vec::new();
        loop {
            let record = socket.receive_record_into(&mut bytes).expect("a record");
            match Message::decode(record.bytes).expect("a contacts record") {
                Message::ContactsCard(uid) => contacts.push((uid, Vec::new())),
                Message::ContactsText(text) => contacts.last_mut().unwrap().1.extend(text),
                Message::ContactsEnd => return contacts,
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn android_gets_the_contacts_and_each_change() {
        let data = tempfile::tempdir().unwrap();
        let folder = data.path().join("contacts");
        let (host, android) = SeqPacket::pair().unwrap();
        let served = {
            let folder = folder.clone();
            std::thread::spawn(move || follow(&host, &folder))
        };
        assert!(receive(&android).is_empty());

        // The folder made, with a card longer than a record in a collection.
        let note = "é".repeat(MAX_RECORD);
        fs::create_dir_all(folder.join("home")).unwrap();
        let card = format!("BEGIN:VCARD\r\nUID:ada\r\nNOTE:{note}\r\nEND:VCARD\r\n");
        fs::write(folder.join("home/ada.vcf"), &card).unwrap();
        let contacts = receive(&android);
        assert_eq!(contacts, [("ada".to_owned(), card.into_bytes())]);

        // A change that shows Android nothing new is not sent.
        fs::write(data.path().join("other"), "another app's").unwrap();
        fs::write(
            folder.join("grace.vcf"),
            "BEGIN:VCARD\nUID:grace\nCLASS:PRIVATE\nEND:VCARD\n",
        )
        .unwrap();
        std::thread::sleep(SETTLE * 2);
        fs::remove_file(folder.join("home/ada.vcf")).unwrap();
        assert!(receive(&android).is_empty());

        drop(android);
        served.join().unwrap().unwrap();
    }
}
