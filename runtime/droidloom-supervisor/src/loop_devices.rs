//! Loop devices that Android leaves on the host.
//!
//! Android's APEX daemon and the cell's image mounts take loop devices from
//! the kernel they share with the host. Their files go with the cell's mounts,
//! but the empty devices stay in the host's `/sys/block`, where programs that
//! read every block device pay for each.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::thread;
use std::time::Duration;

const BLOCK_DEVICES: &str = "/sys/block";
const LOOP_CONTROL: &str = "/dev/loop-control";
/// `LOOP_CTL_REMOVE` in linux/loop.h.
const LOOP_CTL_REMOVE: libc::c_ulong = 0x4c81;

/// The loop devices the host had before a cell started.
pub(crate) struct HostLoopDevices(BTreeSet<u32>);

impl HostLoopDevices {
    pub(crate) fn note() -> Self {
        Self(loop_devices(Path::new(BLOCK_DEVICES)))
    }

    /// Removes the unused loop devices made since, once the cell is gone. The
    /// kernel refuses one that has a file or is open, so any another program
    /// uses stays.
    pub(crate) fn remove_new(&self) {
        // A device the last unmount is still letting go of gets a second try.
        for wait in [Duration::ZERO, Duration::from_millis(200)] {
            thread::sleep(wait);
            match self.remove_unused() {
                Ok(true) => return,
                Ok(false) => {}
                Err(error) => {
                    eprintln!("droidloom-supervisor: unused loop devices stay: {error}");
                    return;
                }
            }
        }
    }

    /// Whether no new device is left.
    fn remove_unused(&self) -> io::Result<bool> {
        let devices = loop_devices(Path::new(BLOCK_DEVICES));
        let mut new = devices.difference(&self.0).peekable();
        if new.peek().is_none() {
            return Ok(true);
        }
        let control = OpenOptions::new()
            .read(true)
            .write(true)
            .open(LOOP_CONTROL)?;
        let mut left = false;
        for index in new {
            // SAFETY: the request takes the device's index by value.
            let result = unsafe {
                libc::ioctl(
                    control.as_raw_fd(),
                    LOOP_CTL_REMOVE,
                    libc::c_ulong::from(*index),
                )
            };
            if result >= 0 {
                continue;
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EBUSY) => left = true,
                Some(libc::ENODEV) => {}
                _ => return Err(error),
            }
        }
        Ok(!left)
    }
}

/// The numbers of the loop devices in `block`.
fn loop_devices(block: &Path) -> BTreeSet<u32> {
    let Ok(entries) = fs::read_dir(block) else {
        return BTreeSet::new();
    };
    entries
        .filter_map(|entry| {
            let name = entry.ok()?.file_name();
            name.to_str()?.strip_prefix("loop")?.parse().ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_whole_loop_devices_count() {
        let block = tempfile::tempdir().unwrap();
        for name in ["loop0", "loop12", "loop", "loop-control", "loop1p1", "sda"] {
            fs::create_dir(block.path().join(name)).unwrap();
        }
        assert_eq!(loop_devices(block.path()), BTreeSet::from([0, 12]));
        assert!(loop_devices(&block.path().join("absent")).is_empty());
    }
}
