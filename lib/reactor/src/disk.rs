//! Whether a file's storage pays for reads that race, asked once when the file opens.
//!
//! The ring runs each positioned read on a kernel worker of its own, so reads of adjacent ranges
//! reach the storage in any order and share one readahead state. FUSE then splits them into small
//! requests its threads serve in the order they take them, and a disk head seeks back for every
//! one that lost the race. Under a block file system the reads a seek left behind keep the head
//! from the seek's. A fast disk wants the depth. Off Linux there is no ring, so no read races.

#[cfg(target_os = "linux")]
use std::ffi::CStr;
#[cfg(target_os = "linux")]
use std::io::Write;
use std::os::fd::BorrowedFd;

#[cfg(target_os = "linux")]
use rustix::fs::{Mode, OFlags};

#[cfg(target_os = "linux")]
use crate::sys;

#[cfg(target_os = "linux")]
const FUSE_SUPER_MAGIC: i64 = 0x6573_5546;
#[cfg(target_os = "linux")]
const BTRFS_SUPER_MAGIC: i64 = 0x9123_683E;
#[cfg(target_os = "linux")]
const SMB2_SUPER_MAGIC: i64 = 0xFE53_4D42;
#[cfg(target_os = "linux")]
const CIFS_SUPER_MAGIC: i64 = 0xFF53_4D42;
#[cfg(target_os = "linux")]
const NFS_SUPER_MAGIC: i64 = 0x6969;
#[cfg(target_os = "linux")]
const MSDOS_SUPER_MAGIC: i64 = 0x4D44;
#[cfg(target_os = "linux")]
const EXFAT_SUPER_MAGIC: i64 = 0x2011_BAB0;
#[cfg(target_os = "linux")]
const NTFS3_SUPER_MAGIC: i64 = 0x7366_746E;
#[cfg(target_os = "linux")]
const NTFS_SB_MAGIC: i64 = 0x5346_544E;
/// The device ids of a btrfs asked, ids are sparse after a device was removed.
#[cfg(target_os = "linux")]
const BTRFS_IDS: u64 = 64;
/// Room for `/sys/dev/block/<major>:<minor>/../queue/rotational`.
#[cfg(target_os = "linux")]
const PATH: usize = 64;

/// Storage traits probed once per device via `fstatfs` and sysfs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Storage {
    /// Reads should be serialized one at a time (rotational disk or FUSE).
    pub(crate) slow: bool,
    /// Filesystem supports non-blocking buffered `RWF_NOWAIT` reads.
    pub(crate) nowait: bool,
    /// A cold read waits for extent and checksum blocks inside the submit, even with
    /// `RWF_NOWAIT` (btrfs).
    pub(crate) blocks_cold: bool,
}

impl Storage {
    /// Whether an open tries `RWF_NOWAIT`. A library scan's small random reads are mostly warm
    /// and keep the try where a cold one blocks.
    pub(crate) const fn tries_inline(self, random: bool) -> bool {
        self.nowait && (random || !self.blocks_cold)
    }
}

/// How reads of one file go out, see [`crate::OsReactor::set_reads`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reads {
    /// In order on FUSE and on rotational disks, free elsewhere.
    #[default]
    Auto,
    /// One at a time in submission order.
    InOrder,
    /// As many at once as the element keeps.
    Free,
}

impl Reads {
    pub(crate) const fn resolve_in_order(self, slow: bool) -> bool {
        match self {
            Reads::Auto => slow,
            Reads::InOrder => true,
            Reads::Free => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn in_order(self, fd: BorrowedFd<'_>, dev: u64) -> bool {
        self.resolve_in_order(probe_storage(fd, dev).slow)
    }
}

/// Whether `fs_type` supports non-blocking buffered `RWF_NOWAIT` reads.
#[cfg(target_os = "linux")]
pub(crate) const fn fs_supports_nowait(fs_type: i64) -> bool {
    !matches!(
        fs_type,
        FUSE_SUPER_MAGIC
            | SMB2_SUPER_MAGIC
            | CIFS_SUPER_MAGIC
            | NFS_SUPER_MAGIC
            | MSDOS_SUPER_MAGIC
            | EXFAT_SUPER_MAGIC
            | NTFS3_SUPER_MAGIC
            | NTFS_SB_MAGIC
    )
}

// `f_type` is narrower than i64 on some targets.
#[cfg(target_os = "linux")]
#[allow(clippy::unnecessary_cast)]
pub(crate) fn probe_storage(fd: BorrowedFd<'_>, dev: u64) -> Storage {
    match rustix::fs::fstatfs(fd).map(|stat| stat.f_type as i64) {
        Ok(FUSE_SUPER_MAGIC) => Storage { slow: true, nowait: false, blocks_cold: false },
        Ok(BTRFS_SUPER_MAGIC) => {
            let slow = btrfs_rotational(fd);
            Storage { slow, nowait: !slow, blocks_cold: true }
        }
        Ok(fs_type) => {
            let slow = rotational(dev);
            Storage { slow, nowait: !slow && fs_supports_nowait(fs_type), blocks_cold: false }
        }
        Err(_) => Storage { slow: rotational(dev), nowait: false, blocks_cold: false },
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn probe_storage(_fd: BorrowedFd<'_>, _dev: u64) -> Storage {
    Storage { slow: false, nowait: false, blocks_cold: false }
}

/// A btrfs file's device number names no block device, the file system tells its devices. In
/// order when any of them is rotational.
#[cfg(target_os = "linux")]
fn btrfs_rotational(fd: BorrowedFd<'_>) -> bool {
    let Ok(max_id) = sys::btrfs_max_id(fd) else {
        return false;
    };
    let mut room = sys::BtrfsDev::default();
    (1..=max_id.min(BTRFS_IDS)).any(|id| {
        sys::btrfs_dev_path(fd, id, &mut room)
            .and_then(|path| rustix::fs::stat(path).ok())
            .is_some_and(|st| rotational(st.st_rdev))
    })
}

/// The block device's `rotational` flag, a partition's from its disk. False for a device of no
/// block queue (tmpfs, network file systems), which keep the free reads.
#[cfg(target_os = "linux")]
pub(crate) fn rotational(dev: u64) -> bool {
    let (major, minor) = (rustix::fs::major(dev), rustix::fs::minor(dev));
    if major == 0 {
        return false;
    }
    let mut path = [0u8; PATH];
    for tail in ["queue/rotational", "../queue/rotational"] {
        let mut w = &mut path[..];
        if write!(w, "/sys/dev/block/{major}:{minor}/{tail}\0").is_err() {
            return false;
        }
        let len = PATH - w.len();
        let Ok(name) = CStr::from_bytes_with_nul(&path[..len]) else {
            return false;
        };
        if let Ok(fd) = rustix::fs::open(name, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty()) {
            let mut flag = [0u8; 2];
            return rustix::io::read(&fd, &mut flag).is_ok_and(|n| n > 0 && flag[0] == b'1');
        }
    }
    false
}

#[cfg(all(test, target_os = "linux"))]
// Test fixtures open files directly.
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests {
    use std::os::fd::AsFd;

    use super::*;

    #[test]
    fn a_device_of_no_block_queue_is_not_rotational() {
        assert!(!rotational(0));
        assert!(!rotational(rustix::fs::makedev(0, 42)));
        assert!(!rotational(rustix::fs::makedev(4095, 1_048_575)), "no such device");
    }

    #[test]
    fn a_fixed_choice_holds_whatever_the_storage() {
        let f = std::fs::File::open("/proc/self/stat").expect("procfs");
        assert!(Reads::InOrder.in_order(f.as_fd(), 0));
        assert!(!Reads::Free.in_order(f.as_fd(), rustix::fs::makedev(8, 0)));
        assert!(!Reads::Auto.in_order(f.as_fd(), 0), "procfs is neither FUSE nor a disk");
    }

    #[test]
    fn a_file_not_on_btrfs_tells_no_btrfs_devices() {
        let f = std::fs::File::open("/proc/self/stat").expect("procfs");
        assert!(sys::btrfs_max_id(f.as_fd()).is_err());
        assert!(sys::btrfs_dev_path(f.as_fd(), 1, &mut sys::BtrfsDev::default()).is_none());
        assert!(!btrfs_rotational(f.as_fd()));
    }

    #[test]
    fn a_stream_on_storage_that_blocks_cold_never_tries_inline() {
        let btrfs = Storage { slow: false, nowait: true, blocks_cold: true };
        assert!(!btrfs.tries_inline(false));
        assert!(btrfs.tries_inline(true));
        assert!(Storage { blocks_cold: false, ..btrfs }.tries_inline(false));
        assert!(!Storage { nowait: false, ..btrfs }.tries_inline(true));
    }

    #[test]
    fn filesystem_nowait_classification_matches_known_magics() {
        for punted in [
            FUSE_SUPER_MAGIC,
            SMB2_SUPER_MAGIC,
            CIFS_SUPER_MAGIC,
            NFS_SUPER_MAGIC,
            MSDOS_SUPER_MAGIC,
            EXFAT_SUPER_MAGIC,
            NTFS3_SUPER_MAGIC,
            NTFS_SB_MAGIC,
        ] {
            assert!(!fs_supports_nowait(punted), "expected punted for {punted:#x}");
        }
        // ext4, btrfs, xfs, tmpfs
        for inline in [0xEF53, BTRFS_SUPER_MAGIC, 0x5846_5342, 0x0102_1994] {
            assert!(fs_supports_nowait(inline), "expected nowait for {inline:#x}");
        }
    }
}
