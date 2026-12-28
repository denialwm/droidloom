//! Android's system modules (APEX), mounted by the host.
//!
//! A module is a zip whose `apex_payload.img` is a filesystem of its own.
//! Android's apexd mounts each one through a loop device, which takes the
//! right to mount a filesystem and the loop driver's control node. The modules
//! come from the read-only partitions the package ships, so the host mounts
//! them before Android starts and the cell gets no loop device. The cell's
//! init keeps this `/apex`, and its apexd takes the mounts as it finds them.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

/// Where Android's partitions keep their modules. `/odm/apex` is a link that
/// only resolves inside the cell, so its target stands here.
const DIRECTORIES: [&str; 5] = [
    "system/apex",
    "system_ext/apex",
    "product/apex",
    "vendor/apex",
    "vendor/odm/apex",
];
const PAYLOAD: &[u8] = b"apex_payload.img";
const MANIFEST: &[u8] = b"apex_manifest.pb";
/// No manifest is near this large; a damaged one must not fill the memory.
const MANIFEST_LIMIT: u64 = 1 << 20;

const STORED: u16 = 0;
const DEFLATED: u16 = 8;

const LOOP_CONTROL: &str = "/dev/loop-control";
/// `LOOP_CTL_GET_FREE` and `LOOP_CONFIGURE` in linux/loop.h.
const LOOP_CTL_GET_FREE: libc::c_ulong = 0x4c82;
const LOOP_CONFIGURE: libc::c_ulong = 0x4c0a;
const LO_FLAGS_READ_ONLY: u32 = 1;
const LO_FLAGS_AUTOCLEAR: u32 = 4;
const LO_FLAGS_DIRECT_IO: u32 = 16;
/// `OVERLAYFS_SUPER_MAGIC` in linux/magic.h.
const OVERLAYFS_SUPER_MAGIC: libc::c_long = 0x794c_7630;
/// Another program can take a free loop device before it is set up here.
const LOOP_ATTEMPTS: u32 = 64;

/// `struct loop_info64` in linux/loop.h.
#[repr(C)]
struct LoopInfo {
    device: u64,
    inode: u64,
    rdevice: u64,
    offset: u64,
    size_limit: u64,
    number: u32,
    encrypt_type: u32,
    encrypt_key_size: u32,
    flags: u32,
    file_name: [u8; 64],
    crypt_name: [u8; 64],
    encrypt_key: [u8; 32],
    init: [u64; 2],
}

/// `struct loop_config` in linux/loop.h.
#[repr(C)]
struct LoopConfig {
    fd: u32,
    block_size: u32,
    info: LoopInfo,
    reserved: [u64; 8],
}

#[derive(Debug, Eq, PartialEq)]
struct Manifest {
    name: String,
    version: i64,
    no_code: bool,
}

#[derive(Debug, Eq, PartialEq)]
struct Payload {
    filesystem: &'static str,
    offset: u64,
    size: u64,
}

/// Mounts every module of the partitions below `root` at `root/apex`, under
/// its name with and without its version, as apexd would.
pub(crate) fn mount_modules(root: &Path) -> io::Result<()> {
    let apex = root.join("apex");
    mount(
        Path::new("tmpfs"),
        &apex,
        Some("tmpfs"),
        libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
        "mode=0755,uid=0,gid=0",
    )?;
    let control = OpenOptions::new()
        .read(true)
        .write(true)
        .open(LOOP_CONTROL)
        .map_err(|error| context(Path::new(LOOP_CONTROL), &error))?;
    for path in modules(root)? {
        mount_module(&control, &path, &apex).map_err(|error| context(&path, &error))?;
    }
    Ok(())
}

/// The module files of every partition, in a stable order.
fn modules(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut modules = Vec::new();
    for directory in DIRECTORIES {
        let directory = root.join(directory);
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(context(&directory, &error)),
        };
        for entry in entries {
            let entry = entry.map_err(|error| context(&directory, &error))?;
            let path = entry.path();
            // A link would resolve on the host.
            if !entry.file_type()?.is_file() {
                return Err(context(&path, &invalid("not a regular file")));
            }
            match path.extension().and_then(|extension| extension.to_str()) {
                Some("apex") => modules.push(path),
                // apexd would unpack one into /data and mount it itself.
                Some("capex") => {
                    return Err(context(&path, &invalid("a compressed module")));
                }
                _ => {}
            }
        }
    }
    modules.sort();
    Ok(modules)
}

fn mount_module(control: &File, path: &Path, apex: &Path) -> io::Result<()> {
    let file = File::open(path)?;
    let directory = central_directory(&file)?;
    let manifest = read_manifest(&file, &directory)?;
    let payload = read_payload(&file, &directory)?;

    let versioned = apex.join(format!("{}@{}", manifest.name, manifest.version));
    let active = apex.join(&manifest.name);
    fs::create_dir(&active).map_err(|error| match error.kind() {
        io::ErrorKind::AlreadyExists => invalid("another file has this module too"),
        _ => error,
    })?;
    fs::create_dir(&versioned)?;

    // The device goes away with its last mount. The descriptor holds it until
    // the filesystem does.
    let (device, _attached) = attach(control, &file, &payload)?;
    let mut flags = libc::MS_RDONLY | libc::MS_NODEV | libc::MS_NOATIME | libc::MS_DIRSYNC;
    if manifest.no_code {
        flags |= libc::MS_NOEXEC;
    }
    mount(&device, &versioned, Some(payload.filesystem), flags, "")?;
    mount(&versioned, &active, None, libc::MS_BIND, "")
}

/// Shows `payload` of `file` as a read-only loop device.
fn attach(control: &File, file: &File, payload: &Payload) -> io::Result<(PathBuf, File)> {
    // SAFETY: both structures are plain integers, for which zero is valid.
    let mut config: LoopConfig = unsafe { std::mem::zeroed() };
    config.fd = u32::try_from(file.as_raw_fd()).map_err(io::Error::other)?;
    // Direct I/O keeps one copy of the module in memory. The kernel falls back
    // to buffered reads where a direct filesystem cannot do it, but overlayfs
    // advertises FMODE_CAN_ODIRECT even when its lower compressed EROFS file
    // does not, causing loop DIO reads to fail with EINVAL in
    // backing_file_read_iter().
    config.block_size = 4096;
    config.info.offset = payload.offset;
    config.info.size_limit = payload.size;
    config.info.flags = LO_FLAGS_READ_ONLY | LO_FLAGS_AUTOCLEAR;
    if !is_overlayfs(file) {
        config.info.flags |= LO_FLAGS_DIRECT_IO;
    }
    for _ in 0..LOOP_ATTEMPTS {
        // SAFETY: the request takes no argument.
        let index = unsafe { libc::ioctl(control.as_raw_fd(), LOOP_CTL_GET_FREE as _) };
        if index < 0 {
            return Err(io::Error::last_os_error());
        }
        let path = PathBuf::from(format!("/dev/loop{index}"));
        let device = File::open(&path)?;
        // SAFETY: `config` outlives the call, which only reads it.
        let result =
            unsafe { libc::ioctl(device.as_raw_fd(), LOOP_CONFIGURE as _, &raw const config) };
        if result == 0 {
            return Ok((path, device));
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EBUSY) {
            return Err(error);
        }
    }
    Err(io::Error::from_raw_os_error(libc::EBUSY))
}

fn is_overlayfs(file: &File) -> bool {
    // SAFETY: zero is a valid statfs, which the kernel fills.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: a live descriptor and one writable structure.
    let result = unsafe { libc::fstatfs(file.as_raw_fd(), &raw mut stat) };
    result == 0 && stat.f_type == OVERLAYFS_SUPER_MAGIC
}

fn mount(
    source: &Path,
    target: &Path,
    filesystem: Option<&str>,
    flags: libc::c_ulong,
    data: &str,
) -> io::Result<()> {
    let source = CString::new(source.as_os_str().as_bytes())?;
    let target = CString::new(target.as_os_str().as_bytes())?;
    let filesystem = filesystem.map(CString::new).transpose()?;
    let data = CString::new(data)?;
    // SAFETY: every pointer is null or a NUL-terminated string that outlives
    // the call; the kernel copies them.
    let result = unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            filesystem
                .as_ref()
                .map_or(std::ptr::null(), |name| name.as_ptr()),
            flags,
            data.as_ptr().cast(),
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn read_manifest(file: &File, directory: &[u8]) -> io::Result<Manifest> {
    let entry = Entry::find(file, directory, MANIFEST)?;
    if entry.size > MANIFEST_LIMIT || entry.compressed > MANIFEST_LIMIT {
        return Err(invalid("an oversized manifest"));
    }
    let mut packed = vec![0; usize::try_from(entry.compressed).map_err(io::Error::other)?];
    file.read_exact_at(&mut packed, entry.offset)?;
    let bytes = match entry.method {
        STORED => packed,
        DEFLATED => {
            let mut bytes = Vec::new();
            flate2::read::DeflateDecoder::new(packed.as_slice())
                .take(MANIFEST_LIMIT)
                .read_to_end(&mut bytes)?;
            bytes
        }
        _ => return Err(invalid("a manifest packed in an unknown way")),
    };
    parse_manifest(&bytes)
}

/// Reads the fields of `apex_manifest.proto` a mount needs.
fn parse_manifest(mut bytes: &[u8]) -> io::Result<Manifest> {
    let mut name = None;
    let mut version = None;
    let mut no_code = false;
    while !bytes.is_empty() {
        let tag = varint(&mut bytes)?;
        match (tag >> 3, tag & 7) {
            (1, 2) => name = Some(field(&mut bytes)?),
            (2, 0) => version = i64::try_from(varint(&mut bytes)?).ok(),
            (6, 0) => no_code = varint(&mut bytes)? != 0,
            (_, 0) => {
                varint(&mut bytes)?;
            }
            (_, 1) => {
                take(&mut bytes, 8)?;
            }
            (_, 2) => {
                field(&mut bytes)?;
            }
            (_, 5) => {
                take(&mut bytes, 4)?;
            }
            _ => return Err(invalid("a damaged manifest")),
        }
    }
    // The name becomes a path below /apex.
    let name = name
        .and_then(|name| std::str::from_utf8(name).ok())
        .filter(|name| {
            name.starts_with(|first: char| first.is_ascii_alphanumeric())
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        })
        .ok_or_else(|| invalid("a manifest without a usable name"))?;
    let version = version
        .filter(|version| *version > 0)
        .ok_or_else(|| invalid("a manifest without a version"))?;
    Ok(Manifest {
        name: name.to_owned(),
        version,
        no_code,
    })
}

fn take<'a>(bytes: &mut &'a [u8], count: usize) -> io::Result<&'a [u8]> {
    let (taken, rest) = bytes
        .split_at_checked(count)
        .ok_or_else(|| invalid("a damaged manifest"))?;
    *bytes = rest;
    Ok(taken)
}

fn field<'a>(bytes: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    let count = usize::try_from(varint(bytes)?).map_err(|_| invalid("a damaged manifest"))?;
    take(bytes, count)
}

fn varint(bytes: &mut &[u8]) -> io::Result<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let byte = take(bytes, 1)?[0];
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(invalid("a damaged manifest"))
}

fn read_payload(file: &File, directory: &[u8]) -> io::Result<Payload> {
    let entry = Entry::find(file, directory, PAYLOAD)?;
    if entry.method != STORED || entry.offset % 4096 != 0 {
        return Err(invalid("a payload that cannot be mounted in place"));
    }
    let mut start = [0; 1082];
    file.read_exact_at(&mut start, entry.offset)?;
    let filesystem = if start[1080..] == [0x53, 0xef] {
        "ext4"
    } else if start[1024..1028] == [0xe2, 0xe1, 0xf5, 0xe0] {
        "erofs"
    } else {
        return Err(invalid("a payload that is neither ext4 nor EROFS"));
    };
    Ok(Payload {
        filesystem,
        offset: entry.offset,
        size: entry.size,
    })
}

/// A file in a zip.
struct Entry {
    method: u16,
    compressed: u64,
    size: u64,
    /// Where its data starts in the zip.
    offset: u64,
}

impl Entry {
    fn find(file: &File, mut directory: &[u8], wanted: &[u8]) -> io::Result<Self> {
        while let Some((header, rest)) = directory.split_at_checked(46) {
            if header[..4] != *b"PK\x01\x02" {
                break;
            }
            let name_size = usize::from(u16_at(header, 28));
            let skipped = usize::from(u16_at(header, 30)) + usize::from(u16_at(header, 32));
            let Some((name, rest)) = rest.split_at_checked(name_size) else {
                break;
            };
            if name == wanted {
                let start = u64::from(u32_at(header, 42));
                let mut local = [0; 30];
                file.read_exact_at(&mut local, start)?;
                if local[..4] != *b"PK\x03\x04" {
                    break;
                }
                return Ok(Self {
                    method: u16_at(header, 10),
                    compressed: u32_at(header, 20).into(),
                    size: u32_at(header, 24).into(),
                    offset: start
                        + 30
                        + u64::from(u16_at(&local, 26))
                        + u64::from(u16_at(&local, 28)),
                });
            }
            let Some(rest) = rest.get(skipped..) else {
                break;
            };
            directory = rest;
        }
        Err(invalid(&format!(
            "no {} inside",
            String::from_utf8_lossy(wanted)
        )))
    }
}

/// The list of a zip's files, which its last record points at.
fn central_directory(file: &File) -> io::Result<Vec<u8>> {
    let length = file.metadata()?.len();
    // The record is 22 bytes and may carry a comment of up to 64 KiB.
    let mut end = vec![0; usize::try_from(length.min(22 + 0xffff)).map_err(io::Error::other)?];
    let start = length - end.len() as u64;
    file.read_exact_at(&mut end, start)?;
    let record = end
        .windows(22)
        .rposition(|window| window[..4] == *b"PK\x05\x06")
        .map(|position| &end[position..])
        .ok_or_else(|| invalid("not a zip"))?;
    let size = u64::from(u32_at(record, 12));
    let offset = u64::from(u32_at(record, 16));
    if offset + size > length {
        return Err(invalid("a damaged zip"));
    }
    let mut directory = vec![0; usize::try_from(size).map_err(io::Error::other)?];
    file.read_exact_at(&mut directory, offset)?;
    Ok(directory)
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn context(path: &Path, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A module as Android builds them: a packed manifest and a page-aligned
    /// payload stored as it is.
    fn module(manifest: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut packed =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        packed.write_all(manifest).unwrap();
        let packed = packed.finish().unwrap();
        let mut zip = Vec::new();
        let mut directory = Vec::new();
        for (name, method, data, size, align) in [
            (MANIFEST, DEFLATED, packed.as_slice(), manifest.len(), 1),
            (PAYLOAD, STORED, payload, payload.len(), 4096),
        ] {
            let start = zip.len();
            let extra = (align - (start + 30 + name.len()) % align) % align;
            let sizes = [data.len(), size].map(|size| u32::try_from(size).unwrap().to_le_bytes());
            zip.extend(b"PK\x03\x04\x0a\0\0\0");
            zip.extend(method.to_le_bytes());
            zip.extend([0; 8]);
            zip.extend(sizes.concat());
            zip.extend(u16::try_from(name.len()).unwrap().to_le_bytes());
            zip.extend(u16::try_from(extra).unwrap().to_le_bytes());
            zip.extend(name);
            zip.extend(vec![0; extra]);
            zip.extend(data);
            directory.extend(b"PK\x01\x02\x0a\0\x0a\0\0\0");
            directory.extend(method.to_le_bytes());
            directory.extend([0; 8]);
            directory.extend(sizes.concat());
            directory.extend(u16::try_from(name.len()).unwrap().to_le_bytes());
            directory.extend([0; 12]);
            directory.extend(u32::try_from(start).unwrap().to_le_bytes());
            directory.extend(name);
        }
        let offset = u32::try_from(zip.len()).unwrap();
        zip.extend(&directory);
        zip.extend(b"PK\x05\x06\0\0\0\0\x02\0\x02\0");
        zip.extend(u32::try_from(directory.len()).unwrap().to_le_bytes());
        zip.extend(offset.to_le_bytes());
        zip.extend([0; 2]);
        zip
    }

    fn file(bytes: &[u8]) -> File {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        file
    }

    /// `com.android.adbd` as the pinned base has it, with a library list.
    const ADBD: &[u8] = b"\n\x10com.android.adbd\x10\xff\xb5\xcf\xb0\x01B\x07libc.so";

    #[test]
    fn a_module_says_its_name_version_and_payload() {
        let mut image = vec![0; 8192];
        image[1080..1082].copy_from_slice(&[0x53, 0xef]);
        let file = file(&module(ADBD, &image));
        let directory = central_directory(&file).unwrap();
        assert_eq!(
            read_manifest(&file, &directory).unwrap(),
            Manifest {
                name: "com.android.adbd".into(),
                version: 370_399_999,
                no_code: false,
            }
        );
        let payload = read_payload(&file, &directory).unwrap();
        assert_eq!((payload.filesystem, payload.size), ("ext4", 8192));
        assert_eq!(payload.offset % 4096, 0);
    }

    #[test]
    fn an_erofs_payload_is_known_by_its_magic() {
        let mut image = vec![0; 4096];
        image[1024..1028].copy_from_slice(&0xe0f5_e1e2_u32.to_le_bytes());
        let file = file(&module(ADBD, &image));
        let directory = central_directory(&file).unwrap();
        assert_eq!(read_payload(&file, &directory).unwrap().filesystem, "erofs");
    }

    #[test]
    fn a_payload_of_an_unknown_filesystem_is_refused() {
        let file = file(&module(ADBD, &[0; 4096]));
        let directory = central_directory(&file).unwrap();
        assert!(read_payload(&file, &directory).is_err());
    }

    #[test]
    fn a_manifest_cannot_name_a_path() {
        for name in ["../data", "a/b", "", ".."] {
            let mut bytes = vec![0x0a, u8::try_from(name.len()).unwrap()];
            bytes.extend(name.as_bytes());
            bytes.extend([0x10, 1]);
            assert!(parse_manifest(&bytes).is_err(), "{name}");
        }
        assert!(parse_manifest(b"\n\x01a").is_err());
        assert!(parse_manifest(b"\n\x05a").is_err());
        assert!(parse_manifest(b"\n\x01a\x10\x01\x30\x01").unwrap().no_code);
    }

    #[test]
    fn damaged_zips_are_errors() {
        let whole = module(ADBD, &[0; 4096]);
        for length in [0, 10, 22, whole.len() - 23] {
            assert!(central_directory(&file(&whole[..length])).is_err());
        }
        let file = file(b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0");
        let directory = central_directory(&file).unwrap();
        assert!(Entry::find(&file, &directory, PAYLOAD).is_err());
    }

    #[test]
    fn modules_come_from_every_partition_and_never_compressed() {
        let root = tempfile::tempdir().unwrap();
        for path in [
            "system/apex/b.apex",
            "system/apex/note",
            "vendor/apex/a.apex",
        ] {
            let path = root.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        assert_eq!(
            modules(root.path()).unwrap(),
            ["system/apex/b.apex", "vendor/apex/a.apex"].map(|path| root.path().join(path))
        );
        fs::write(root.path().join("system/apex/c.capex"), "").unwrap();
        assert!(modules(root.path()).is_err());
        fs::remove_file(root.path().join("system/apex/c.capex")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", root.path().join("system/apex/d.apex")).unwrap();
        assert!(modules(root.path()).is_err());
    }

    /// Mounts the modules of a real base. Run as root on a machine of its own:
    /// `APEX_TEST_ROOT=DIR cargo test -p droidloom-supervisor -- --ignored apex`,
    /// with the partitions in DIR.
    #[test]
    #[ignore = "needs root and Android's partitions"]
    fn every_module_of_a_base_mounts() {
        let root = PathBuf::from(std::env::var_os("APEX_TEST_ROOT").unwrap());
        let files = modules(&root).unwrap();
        let started = std::time::Instant::now();
        mount_modules(&root).unwrap();
        println!("{} modules in {:?}", files.len(), started.elapsed());
        let mounted = fs::read_dir(root.join("apex")).unwrap().count();
        assert_eq!(mounted, files.len() * 2);
        for entry in fs::read_dir(root.join("apex")).unwrap() {
            assert!(entry.unwrap().path().join("apex_manifest.pb").is_file());
        }
    }
}
