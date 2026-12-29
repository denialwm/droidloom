//! The host user's contacts, as Android may see them.
//!
//! They are the vCard files in `$XDG_DATA_HOME/contacts` and in its
//! subfolders, one level down, as vdirsyncer keeps a collection in each. The
//! cards go to Android as they are; nothing here writes to the folder. A card
//! marked `CLASS:PRIVATE` or `CLASS:CONFIDENTIAL` stays on the host.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

/// A longer card goes without its photo.
const MAX_CARD: usize = 1024 * 1024;

/// One contact of the host.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Card {
    /// The card's `UID`, or its file and place in it when it has none.
    pub uid: String,
    /// The vCard, from `BEGIN:VCARD` to `END:VCARD`.
    pub text: String,
}

/// `$XDG_DATA_HOME/contacts`, else `~/.local/share/contacts`.
pub fn folder() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .map(|data| data.join("contacts"))
}

/// The folder and its collections, the ones that exist.
pub fn folders(folder: &Path) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = entries(folder)
        .into_iter()
        .filter(|path| path.is_dir())
        .collect();
    if folder.is_dir() {
        folders.insert(0, folder.to_owned());
    }
    folders
}

/// Every contact Android may see. One in two collections, by `UID`, is taken
/// once, and is private when either card says so; a file that cannot be read
/// is skipped.
pub fn cards(folder: &Path) -> Vec<Card> {
    let mut cards: Vec<Card> = Vec::new();
    let mut seen = HashSet::new();
    let mut kept_back = HashSet::new();
    for path in folders(folder).iter().flat_map(|folder| entries(folder)) {
        let vcard = path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("vcf"));
        if !vcard || !path.is_file() {
            continue;
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("droidloom-host-contacts: {}: {error}", path.display());
                continue;
            }
        };
        let place = path.strip_prefix(folder).unwrap_or(&path).to_string_lossy();
        for (index, lines) in split(&String::from_utf8_lossy(&bytes))
            .into_iter()
            .enumerate()
        {
            let uid = value(&lines, "UID").unwrap_or_else(|| format!("{place}#{index}"));
            if private(&lines) {
                kept_back.insert(uid);
            } else if seen.insert(uid.clone()) {
                cards.push(Card {
                    uid,
                    text: text(&lines),
                });
            }
        }
    }
    cards.retain(|card| !kept_back.contains(&card.uid));
    cards
}

/// The contact with this `uid`, if Android may see it.
pub fn find(folder: &Path, uid: &str) -> Option<Card> {
    cards(folder).into_iter().find(|card| card.uid == uid)
}

/// What a folder holds and does not hide, by name.
fn entries(folder: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| !hidden(&entry.file_name()))
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    paths
}

/// Editors and syncs write under hidden names first.
fn hidden(name: &OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".")
}

/// The unfolded lines of each card, without its `BEGIN` and `END`.
fn split(text: &str) -> Vec<Vec<String>> {
    let mut lines: Vec<String> = Vec::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        match (line.strip_prefix([' ', '\t']), lines.last_mut()) {
            (Some(rest), Some(last)) => last.push_str(rest),
            _ => lines.push(line.to_owned()),
        }
    }
    let mut cards = Vec::new();
    let mut card = None;
    for line in lines {
        let bare = line.trim();
        if bare.eq_ignore_ascii_case("BEGIN:VCARD") {
            card = Some(Vec::new());
        } else if bare.eq_ignore_ascii_case("END:VCARD") {
            cards.extend(card.take());
        } else if let Some(card) = card.as_mut().filter(|_| !bare.is_empty()) {
            card.push(line);
        }
    }
    cards
}

/// A line's property, without its group and parameters, and its value.
fn property(line: &str) -> Option<(&str, &str)> {
    let mut quoted = false;
    let colon = line.find(|character| {
        quoted ^= character == '"';
        character == ':' && !quoted
    })?;
    let name = line[..colon].split(';').next()?;
    let name = name.rsplit('.').next()?;
    Some((name, line[colon + 1..].trim()))
}

fn value(lines: &[String], name: &str) -> Option<String> {
    lines
        .iter()
        .filter_map(|line| property(line))
        .find(|(property, value)| property.eq_ignore_ascii_case(name) && !value.is_empty())
        .map(|(_, value)| value.to_owned())
}

fn private(lines: &[String]) -> bool {
    value(lines, "CLASS").is_some_and(|class| {
        class.eq_ignore_ascii_case("PRIVATE") || class.eq_ignore_ascii_case("CONFIDENTIAL")
    })
}

fn text(lines: &[String]) -> String {
    let length: usize = lines.iter().map(|line| line.len() + 2).sum();
    let mut text = String::from("BEGIN:VCARD\r\n");
    for line in lines {
        let photo = property(line).is_some_and(|(name, _)| name.eq_ignore_ascii_case("PHOTO"));
        if photo && length > MAX_CARD {
            continue;
        }
        match line.split_once(";base64,").filter(|_| photo) {
            // vCard 4.0 has a photo as a `data:` URI, which Android's parser
            // does not read; it does read the encoding of 3.0 in both.
            Some((head, photo)) if head.contains(":data:") => {
                text.push_str("PHOTO;ENCODING=B:");
                text.push_str(photo);
            }
            _ => text.push_str(line),
        }
        text.push_str("\r\n");
    }
    text.push_str("END:VCARD\r\n");
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(folder: &Path, name: &str, text: &str) {
        let path = folder.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn cards_come_from_the_folder_and_its_collections() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        write(
            folder,
            "ada.vcf",
            "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:ada\r\nFN:Ada Love\r\n lace\r\nEND:VCARD\r\n",
        );
        write(
            folder,
            "home/two.vcf",
            "BEGIN:VCARD\nUID:grace\nFN:Grace\nEND:VCARD\nBEGIN:VCARD\nFN:No name\nEND:VCARD\n",
        );
        write(
            folder,
            "work/ada.vcf",
            "BEGIN:VCARD\nUID:ada\nFN:Again\nEND:VCARD\n",
        );
        write(
            folder,
            "home/deeper/x.vcf",
            "BEGIN:VCARD\nUID:x\nEND:VCARD\n",
        );
        write(folder, ".ada.vcf", "BEGIN:VCARD\nUID:hidden\nEND:VCARD\n");
        write(folder, "notes.txt", "BEGIN:VCARD\nUID:text\nEND:VCARD\n");
        let cards = cards(folder);
        let uids: Vec<&str> = cards.iter().map(|card| card.uid.as_str()).collect();
        assert_eq!(uids, ["ada", "grace", "home/two.vcf#1"]);
        assert_eq!(
            cards[0].text,
            "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:ada\r\nFN:Ada Lovelace\r\nEND:VCARD\r\n"
        );
        assert_eq!(find(folder, "grace"), Some(cards[1].clone()));
        assert_eq!(find(folder, "x"), None);
    }

    #[test]
    fn a_private_card_stays_on_the_host() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        for (name, class) in [
            ("a", "CLASS:PRIVATE"),
            ("b", "item1.class;X=\"a:b\":confidential"),
            ("c", "CLASS:PUBLIC"),
        ] {
            let card = format!("BEGIN:VCARD\nUID:{name}\nFN:{name}\n{class}\nEND:VCARD\n");
            write(folder, &format!("{name}.vcf"), &card);
        }
        // Another collection has it without the mark.
        write(folder, "0.vcf", "BEGIN:VCARD\nUID:a\nEND:VCARD\n");
        let cards = cards(folder);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].uid, "c");
        assert_eq!(find(folder, "a"), None);
    }

    #[test]
    fn an_oversized_card_loses_only_its_photo() {
        let folder = tempfile::tempdir().unwrap();
        let photo = "A".repeat(MAX_CARD);
        let card = format!("BEGIN:VCARD\nUID:a\nPHOTO;ENCODING=b:{photo}\nFN:A\nEND:VCARD\n");
        write(folder.path(), "a.vcf", &card);
        assert_eq!(
            cards(folder.path())[0].text,
            "BEGIN:VCARD\r\nUID:a\r\nFN:A\r\nEND:VCARD\r\n"
        );
    }

    #[test]
    fn a_photo_in_a_data_uri_is_one_android_reads() {
        let folder = tempfile::tempdir().unwrap();
        write(
            folder.path(),
            "a.vcf",
            "BEGIN:VCARD\nVERSION:4.0\nUID:a\nPHOTO:data:image/jpeg;base64,/9j/\n 4AAQ\nEND:VCARD\n",
        );
        assert_eq!(
            cards(folder.path())[0].text,
            "BEGIN:VCARD\r\nVERSION:4.0\r\nUID:a\r\nPHOTO;ENCODING=B:/9j/4AAQ\r\nEND:VCARD\r\n"
        );
    }

    #[test]
    fn no_folder_holds_no_one() {
        let folder = tempfile::tempdir().unwrap();
        assert!(cards(&folder.path().join("contacts")).is_empty());
        assert!(folders(&folder.path().join("contacts")).is_empty());
    }
}
