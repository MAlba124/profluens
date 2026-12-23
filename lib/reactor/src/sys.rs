//! Every `unsafe` of the crate lives here.
#![allow(unsafe_code)]

use std::alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error};
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::fd::{BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::ptr::NonNull;

use profluens_core::buffer::Buffer;
use stein_io::queue::{Group, Mem, Queue, RingPage};

#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn fadvise(fd: RawFd, offset: u64, len: u64, advice: i32) -> io::Result<()> {
    // SAFETY: integers only.
    let ret = unsafe { libc::posix_fadvise(fd, offset as libc::off_t, len as libc::off_t, advice) };
    if ret != 0 { Err(io::Error::from_raw_os_error(ret)) } else { Ok(()) }
}

/// Linux's advice numbers mapped as stein-io's kqueue backend maps them. `SEQUENTIAL` turns
/// read-ahead on with `F_RDAHEAD`, `RANDOM` turns it off, others do nothing.
#[cfg(target_vendor = "apple")]
pub fn fadvise(fd: RawFd, _offset: u64, _len: u64, advice: i32) -> io::Result<()> {
    use crate::hygiene::{POSIX_FADV_RANDOM, POSIX_FADV_SEQUENTIAL};
    let ahead = match advice {
        POSIX_FADV_SEQUENTIAL => 1,
        POSIX_FADV_RANDOM => 0,
        _ => return Ok(()),
    };
    // SAFETY: integers only.
    let ret = unsafe { libc::fcntl(fd, libc::F_RDAHEAD, ahead) };
    if ret < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

#[cfg(target_os = "linux")]
pub fn sync_file_range(fd: RawFd, offset: u64, len: u64, flags: u32) -> io::Result<()> {
    // SAFETY: integers only.
    let ret =
        unsafe { libc::sync_file_range(fd, offset as libc::off64_t, len as libc::off64_t, flags) };
    if ret < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Bionic wraps it from API 26, the libc crate does not bind it.
/// ARM32 EABI uses `arm_sync_file_range(fd, flags, offset, len)` with 64-bit values split into
/// 32-bit words explicitly to avoid AAPCS variadic padding in `r3`.
#[cfg(all(target_os = "android", target_arch = "arm"))]
pub fn sync_file_range(fd: RawFd, offset: u64, len: u64, flags: u32) -> io::Result<()> {
    #[cfg(target_endian = "little")]
    let (off_lo, off_hi, len_lo, len_hi) =
        (offset as u32, (offset >> 32) as u32, len as u32, (len >> 32) as u32);
    #[cfg(target_endian = "big")]
    let (off_lo, off_hi, len_lo, len_hi) =
        ((offset >> 32) as u32, offset as u32, (len >> 32) as u32, len as u32);
    // SAFETY: integers only.
    let ret = unsafe {
        libc::syscall(libc::SYS_arm_sync_file_range, fd, flags, off_lo, off_hi, len_lo, len_hi)
    };
    if ret < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

#[cfg(all(target_os = "android", target_arch = "x86"))]
pub fn sync_file_range(fd: RawFd, offset: u64, len: u64, flags: u32) -> io::Result<()> {
    let (off_lo, off_hi) = (offset as u32, (offset >> 32) as u32);
    let (len_lo, len_hi) = (len as u32, (len >> 32) as u32);
    // SAFETY: integers only.
    let ret = unsafe {
        libc::syscall(libc::SYS_sync_file_range, fd, off_lo, off_hi, len_lo, len_hi, flags)
    };
    if ret < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

#[cfg(all(target_os = "android", target_pointer_width = "64"))]
pub fn sync_file_range(fd: RawFd, offset: u64, len: u64, flags: u32) -> io::Result<()> {
    let (offset, len) = (offset as libc::off64_t, len as libc::off64_t);
    // SAFETY: integers only.
    let ret = unsafe { libc::syscall(libc::SYS_sync_file_range, fd, offset, len, flags) };
    if ret < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// `fsync(2)` of the whole file, more than asked, as stein-io's kqueue backend runs it.
#[cfg(target_vendor = "apple")]
pub fn sync_file_range(fd: RawFd, _offset: u64, _len: u64, _flags: u32) -> io::Result<()> {
    // SAFETY: integers only.
    let ret = unsafe { libc::fsync(fd) };
    if ret < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// `FS_IOC_FIEMAP`, `_IOWR('f', 11, struct fiemap)` of its 32 byte header.
#[cfg(target_os = "linux")]
const FS_IOC_FIEMAP: libc::c_ulong = 0xC020_660B;
/// `FIEMAP_EXTENT_*` flags from `<linux/fiemap.h>` where `physical + (at - logical)` is invalid.
#[cfg(target_os = "linux")]
const FIEMAP_EXTENT_UNKNOWN: u32 = 0x0002;
#[cfg(target_os = "linux")]
const FIEMAP_EXTENT_DELALLOC: u32 = 0x0004;
#[cfg(target_os = "linux")]
const FIEMAP_EXTENT_ENCODED: u32 = 0x0008;
#[cfg(target_os = "linux")]
const FIEMAP_EXTENT_DATA_ENCRYPTED: u32 = 0x0080;
#[cfg(target_os = "linux")]
const FIEMAP_EXTENT_NOT_ALIGNED: u32 = 0x0100;
#[cfg(target_os = "linux")]
const FIEMAP_EXTENT_DATA_INLINE: u32 = 0x0200;
#[cfg(target_os = "linux")]
const FIEMAP_EXTENT_DATA_TAIL: u32 = 0x0400;
#[cfg(target_os = "linux")]
const FIEMAP_EXTENT_NONLINEAR: u32 = FIEMAP_EXTENT_UNKNOWN
    | FIEMAP_EXTENT_DELALLOC
    | FIEMAP_EXTENT_ENCODED
    | FIEMAP_EXTENT_DATA_ENCRYPTED
    | FIEMAP_EXTENT_NOT_ALIGNED
    | FIEMAP_EXTENT_DATA_INLINE
    | FIEMAP_EXTENT_DATA_TAIL;

/// `struct fiemap` with room for one `struct fiemap_extent`, linux/fiemap.h.
#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Default)]
struct Fiemap {
    start: u64,
    length: u64,
    flags: u32,
    mapped: u32,
    count: u32,
    reserved: u32,
    extent: FiemapExtent,
}

#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Default)]
struct FiemapExtent {
    logical: u64,
    physical: u64,
    length: u64,
    reserved64: [u64; 2],
    flags: u32,
    reserved: [u32; 3],
}

#[cfg(target_os = "linux")]
const _: () = assert!(std::mem::size_of::<Fiemap>() == 32 + 56);

/// The device byte that byte `at` of the file `fd` lies at, None past its logical end, in a hole,
/// not yet placed, or inside a non-linear extent. An error where the file system maps no extents
/// (tmpfs, FUSE).
#[cfg(target_os = "linux")]
pub fn physical(fd: BorrowedFd<'_>, at: u64) -> io::Result<Option<u64>> {
    let mut map = Fiemap { start: at, length: 1, count: 1, ..Fiemap::default() };
    // SAFETY: the kernel reads the header and writes at most `count` extents behind it, one fits.
    let ret = unsafe { libc::ioctl(fd.as_raw_fd(), FS_IOC_FIEMAP as _, &raw mut map) };
    if ret < 0 {
        let error = io::Error::last_os_error();
        // past the largest file the file system holds is past this one's end
        return if error.raw_os_error() == Some(libc::EFBIG) { Ok(None) } else { Err(error) };
    }
    if map.mapped == 0 {
        return Ok(None);
    }
    let stat =
        rustix::fs::fstat(fd).map_err(|err| io::Error::from_raw_os_error(err.raw_os_error()))?;
    if at >= stat.st_size.max(0) as u64 {
        return Ok(None);
    }
    let extent = &map.extent;
    let inside = at >= extent.logical && at - extent.logical < extent.length;
    let linear = extent.flags & FIEMAP_EXTENT_NONLINEAR == 0;
    Ok((inside && linear).then(|| extent.physical.checked_add(at - extent.logical)).flatten())
}

/// No extent map is asked off Linux, an `Unsupported` error.
#[cfg(not(target_os = "linux"))]
pub fn physical(_fd: BorrowedFd<'_>, _at: u64) -> io::Result<Option<u64>> {
    Err(io::ErrorKind::Unsupported.into())
}

/// `BTRFS_IOC_FS_INFO`, `_IOR(0x94, 31, 1024 bytes)`.
#[cfg(target_os = "linux")]
const BTRFS_FS_INFO: libc::c_ulong = 0x8400_941F;
/// `BTRFS_IOC_DEV_INFO`, `_IOWR(0x94, 30, 4096 bytes)`.
#[cfg(target_os = "linux")]
const BTRFS_DEV_INFO: libc::c_ulong = 0xD000_941E;
/// Where `path` lies in `btrfs_ioctl_dev_info_args`, in u64 words.
#[cfg(target_os = "linux")]
const BTRFS_DEV_PATH: usize = 384;

/// `btrfs_ioctl_dev_info_args`, the device id first and the path last.
#[cfg(target_os = "linux")]
pub(crate) struct BtrfsDev([u64; 512]);

#[cfg(target_os = "linux")]
impl Default for BtrfsDev {
    fn default() -> Self {
        BtrfsDev([0; 512])
    }
}

/// The highest device id of the btrfs `fd` is on, an error on any other file system.
#[cfg(target_os = "linux")]
pub(crate) fn btrfs_max_id(fd: BorrowedFd<'_>) -> io::Result<u64> {
    // `btrfs_ioctl_fs_info_args`, `max_id` first
    let mut info = [0u64; 128];
    // SAFETY: the kernel writes the 1024 bytes the request names into `info`.
    let ret = unsafe { libc::ioctl(fd.as_raw_fd(), BTRFS_FS_INFO as _, info.as_mut_ptr()) };
    if ret < 0 { Err(io::Error::last_os_error()) } else { Ok(info[0]) }
}

/// The path of device `id` of the btrfs `fd` is on, none for an id the file system does not hold.
#[cfg(target_os = "linux")]
pub(crate) fn btrfs_dev_path<'a>(
    fd: BorrowedFd<'_>,
    id: u64,
    room: &'a mut BtrfsDev,
) -> Option<&'a std::ffi::CStr> {
    room.0.fill(0);
    room.0[0] = id;
    // SAFETY: the kernel reads and writes the 4096 bytes the request names in `room`.
    let ret = unsafe { libc::ioctl(fd.as_raw_fd(), BTRFS_DEV_INFO as _, room.0.as_mut_ptr()) };
    if ret < 0 {
        return None;
    }
    let path = &room.0[BTRFS_DEV_PATH..];
    // SAFETY: the words are plain bytes, the slice stays inside `room`.
    let bytes = unsafe { std::slice::from_raw_parts(path.as_ptr().cast::<u8>(), path.len() * 8) };
    std::ffi::CStr::from_bytes_until_nul(bytes).ok()
}

pub(crate) fn adopt(fd: RawFd) -> OwnedFd {
    // SAFETY: the kernel made it for this completion and nobody else holds it.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

/// Positioned read on a reactor-owned descriptor kept open until the worker job completes.
pub(crate) fn pread_raw(fd: RawFd, buf: &mut [u8], offset: u64) -> rustix::io::Result<usize> {
    // SAFETY: `OsReactor` keeps `Slot::fd` open while `slot.flying > 0` and leaks `slots` if
    // teardown quiesce times out.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    rustix::io::pread(borrowed, buf, offset)
}

/// Positioned write on a reactor-owned descriptor kept open until the worker job completes.
pub(crate) fn pwrite_raw(fd: RawFd, buf: &[u8], offset: u64) -> rustix::io::Result<usize> {
    // SAFETY: same lifetime invariant as `pread_raw`.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    rustix::io::pwrite(borrowed, buf, offset)
}

/// The whole of a buffer, for the kernel to read or receive into. The op table keeps it until
/// the op's last completion, and moving a `Memory` view moves no byte.
pub(crate) fn into(buf: &mut Buffer) -> Mem {
    into_range(buf, 0, u32::MAX)
}

pub(crate) fn into_range(buf: &mut Buffer, at: u32, len: u32) -> Mem {
    let full = buf.memory.as_mut_full();
    let from = (at as usize).min(full.len());
    let to = from + (len as usize).min(full.len() - from);
    let part = &mut full[from..to];
    // SAFETY: as above, and `as_mut_full` made the view the slot's only one.
    unsafe { Mem::raw(part.as_mut_ptr(), part.len()) }
}

pub(crate) fn from(buf: &Buffer, skip: usize) -> Mem {
    let data = buf.memory.data();
    let rest = data.get(skip..).unwrap_or(&[]);
    // SAFETY: as for `into`. The kernel only reads, so shared views are not disturbed.
    unsafe { Mem::raw(rest.as_ptr().cast_mut(), rest.len()) }
}

pub(crate) fn block(room: &mut [u8], at: usize, len: usize) -> Mem {
    let (from, to) = (at.min(room.len()), (at + len).min(room.len()));
    let part = &mut room[from..to];
    // SAFETY: the reactor keeps the block past the queue's drop and lends it to one op at a time.
    unsafe { Mem::raw(part.as_mut_ptr(), part.len()) }
}

/// The entries of a buffer group, aligned to the OS page size the queue asks for, which is above
/// [`RingPage`]'s own on a kernel of 16 or 64 KiB pages.
pub(crate) struct GroupPage {
    at: NonNull<RingPage>,
    layout: Layout,
}

// SAFETY: it owns its allocation alone, as a box does.
unsafe impl Send for GroupPage {}

impl GroupPage {
    pub(crate) fn new() -> GroupPage {
        let layout = Layout::new::<RingPage>();
        // an OS page size that is no alignment leaves the 4 KiB the queue falls back to
        let layout = layout.align_to(profluens_memory::mmap::page_size()).unwrap_or(layout);
        // SAFETY: the layout is a `RingPage`'s, never of size 0.
        let at = NonNull::new(unsafe { alloc_zeroed(layout) }.cast());
        GroupPage { at: at.unwrap_or_else(|| handle_alloc_error(layout)), layout }
    }

    pub(crate) fn clear(&mut self) {
        // SAFETY: allocated in `new` and owned alone, no group holds it here.
        unsafe { self.at.write_bytes(0, 1) }
    }
}

impl Drop for GroupPage {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { dealloc(self.at.as_ptr().cast(), self.layout) }
    }
}

pub(crate) fn add_group(
    q: &mut Queue,
    page: &mut GroupPage,
    entries: u16,
) -> Result<Group, stein_io::IoError> {
    // SAFETY: the page is on the heap, zeroed, kept past the queue's drop and untouched until
    // removal.
    unsafe { q.add_group(page.at.as_ptr().cast(), entries) }
}

pub(crate) fn set_sockopt(fd: RawFd, level: i32, name: i32, value: i32) {
    let v = value.to_ne_bytes();
    // SAFETY: four bytes of option value and their length.
    let _ = unsafe { libc::setsockopt(fd, level, name, v.as_ptr().cast(), 4) };
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn word(w: &mut [u8; 8]) -> Mem {
    // SAFETY: the reactor's drop drains its queue before the box goes, or leaks both.
    unsafe { Mem::raw(w.as_mut_ptr(), 8) }
}

/// Drop the queue of a reactor whose drop drained it.
pub(crate) fn drop_queue(q: &mut std::mem::ManuallyDrop<Queue>) {
    // SAFETY: only the reactor's drop calls this, once, and uses the queue no more.
    unsafe { std::mem::ManuallyDrop::drop(q) }
}

/// Why a DNS record query produced no response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QueryError {
    NoRecord,
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    Unsupported,
}

/// Class IN (RFC 1035 section 3.2.4).
const C_IN: libc::c_int = 1;

/// Opaque `res_ninit` state (568 bytes on x86_64 in glibc 2.42, 552 on Darwin), over-allocated,
/// no layout.
#[cfg(not(any(target_env = "musl", target_os = "android")))]
#[repr(C, align(16))]
struct ResState([u8; 4096]);

// In libc.so.6 since glibc 2.34, and in Darwin's libresolv under `res_9_` names. `resolv.h`
// macros map the plain names here. Darwin's `res_ndestroy` also frees what its init allocated.
#[cfg(not(any(target_env = "musl", target_os = "android")))]
#[cfg_attr(target_vendor = "apple", link(name = "resolv"))]
unsafe extern "C" {
    #[cfg_attr(target_os = "linux", link_name = "__res_ninit")]
    #[cfg_attr(target_vendor = "apple", link_name = "res_9_ninit")]
    fn res_ninit(state: *mut ResState) -> libc::c_int;
    #[cfg_attr(target_vendor = "apple", link_name = "res_9_nquery")]
    fn res_nquery(
        state: *mut ResState,
        dname: *const libc::c_char,
        class: libc::c_int,
        kind: libc::c_int,
        answer: *mut u8,
        anslen: libc::c_int,
    ) -> libc::c_int;
    #[cfg_attr(target_os = "linux", link_name = "__res_nclose")]
    #[cfg_attr(target_vendor = "apple", link_name = "res_9_ndestroy")]
    fn res_nclose(state: *mut ResState);
}

/// One blocking query of `host` for `kind` records (RFC 1035 4.1.2).
#[cfg(not(any(target_env = "musl", target_os = "android")))]
pub(crate) fn query(host: &std::ffi::CStr, kind: u16, out: &mut [u8]) -> Result<usize, QueryError> {
    let mut state = ResState([0; 4096]);
    let len = libc::c_int::try_from(out.len()).unwrap_or(libc::c_int::MAX);
    // SAFETY: zeroed state larger than the struct, a terminated name and `len` bytes of room.
    let n = unsafe {
        if res_ninit(&mut state) != 0 {
            return Err(QueryError::NoRecord);
        }
        let n = res_nquery(
            &mut state,
            host.as_ptr(),
            C_IN,
            libc::c_int::from(kind),
            out.as_mut_ptr(),
            len,
        );
        res_nclose(&mut state);
        n
    };
    usize::try_from(n).ok().filter(|n| *n > 0).map(|n| n.min(out.len())).ok_or(QueryError::NoRecord)
}

/// Validates an Android NDK DNS wire response. Non-zero rcode (such as NXDOMAIN or SERVFAIL),
/// truncated headers, and empty answer sections (NODATA) all map to `QueryError::NoRecord`.
#[cfg_attr(not(any(target_os = "android", test)), allow(dead_code))]
pub(crate) fn validate_dns_answer(
    rcode: libc::c_int,
    raw_len: libc::c_int,
    packet: &[u8],
) -> Result<usize, QueryError> {
    if rcode != 0 {
        return Err(QueryError::NoRecord);
    }
    let len = usize::try_from(raw_len)
        .ok()
        .map(|count| count.min(packet.len()))
        .filter(|&count| count >= 12)
        .ok_or(QueryError::NoRecord)?;
    let ancount = u16::from_be_bytes([packet[6], packet[7]]);
    if ancount == 0 {
        return Err(QueryError::NoRecord);
    }
    Ok(len)
}

/// Android NDK multinetwork DNS lookup (API 29+), loaded dynamically from `libandroid.so`.
/// Returns `QueryError::Unsupported` on older Android versions without `android_res_nquery`.
#[cfg(target_os = "android")]
pub(crate) fn query(host: &std::ffi::CStr, kind: u16, out: &mut [u8]) -> Result<usize, QueryError> {
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    type NQueryFn = unsafe extern "C" fn(
        u64,
        *const libc::c_char,
        libc::c_int,
        libc::c_int,
        u32,
    ) -> libc::c_int;
    type NResultFn =
        unsafe extern "C" fn(libc::c_int, *mut libc::c_int, *mut u8, libc::size_t) -> libc::c_int;
    type CancelFn = unsafe extern "C" fn(libc::c_int);

    struct AndroidDns {
        nquery: NQueryFn,
        nresult: NResultFn,
        cancel: CancelFn,
    }

    static API: OnceLock<Option<AndroidDns>> = OnceLock::new();
    let api = API
        .get_or_init(|| {
            // SAFETY: `libandroid.so` stays resident for the process lifetime.
            unsafe {
                let handle = libc::dlopen(c"libandroid.so".as_ptr(), libc::RTLD_LAZY);
                if handle.is_null() {
                    return None;
                }
                let q = libc::dlsym(handle, c"android_res_nquery".as_ptr());
                let r = libc::dlsym(handle, c"android_res_nresult".as_ptr());
                let c = libc::dlsym(handle, c"android_res_cancel".as_ptr());
                if q.is_null() || r.is_null() || c.is_null() {
                    return None;
                }
                Some(AndroidDns {
                    nquery: std::mem::transmute::<*mut libc::c_void, NQueryFn>(q),
                    nresult: std::mem::transmute::<*mut libc::c_void, NResultFn>(r),
                    cancel: std::mem::transmute::<*mut libc::c_void, CancelFn>(c),
                })
            }
        })
        .as_ref()
        .ok_or(QueryError::Unsupported)?;

    // SAFETY: terminated host string, default network (NETWORK_UNSPECIFIED = 0).
    let fd = unsafe { (api.nquery)(0, host.as_ptr(), C_IN, libc::c_int::from(kind), 0) };
    if fd < 0 {
        return Err(QueryError::NoRecord);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    loop {
        let remaining_ms =
            deadline.saturating_duration_since(Instant::now()).as_millis().min(i32::MAX as u128)
                as libc::c_int;
        if remaining_ms == 0 {
            // SAFETY: `fd` was returned by `android_res_nquery` and has not been closed.
            unsafe { (api.cancel)(fd) };
            return Err(QueryError::NoRecord);
        }
        // SAFETY: valid `pollfd` pointer for one descriptor.
        let ready = unsafe { libc::poll(&mut pfd, 1, remaining_ms) };
        if ready > 0 {
            break;
        }
        if ready < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        // SAFETY: `fd` was returned by `android_res_nquery` and has not been closed.
        unsafe { (api.cancel)(fd) };
        return Err(QueryError::NoRecord);
    }
    let mut rcode: libc::c_int = 0;
    // SAFETY: `android_res_nresult` reads into `out` and unconditionally closes `fd`.
    let raw_len = unsafe { (api.nresult)(fd, &mut rcode, out.as_mut_ptr(), out.len()) };
    validate_dns_answer(rcode, raw_len, out)
}

#[cfg(target_env = "musl")]
pub(crate) fn query(host: &std::ffi::CStr, kind: u16, out: &mut [u8]) -> Result<usize, QueryError> {
    unsafe extern "C" {
        fn res_query(
            dname: *const libc::c_char,
            class: libc::c_int,
            kind: libc::c_int,
            answer: *mut u8,
            anslen: libc::c_int,
        ) -> libc::c_int;
    }
    let len = libc::c_int::try_from(out.len()).unwrap_or(libc::c_int::MAX);
    // SAFETY: a terminated name and `len` bytes of answer room.
    let n =
        unsafe { res_query(host.as_ptr(), C_IN, libc::c_int::from(kind), out.as_mut_ptr(), len) };
    usize::try_from(n).ok().filter(|n| *n > 0).map(|n| n.min(out.len())).ok_or(QueryError::NoRecord)
}

/// A kqueue of its own with one `EVFILT_USER` event, readable once fired. The bell on Apple.
#[cfg(target_vendor = "apple")]
pub(crate) fn user_event() -> Result<OwnedFd, rustix::io::Errno> {
    use rustix::event::kqueue::{self, EventFlags, UserFlags};
    let kq = kqueue::kqueue()?;
    rustix::io::fcntl_setfd(&kq, rustix::io::FdFlags::CLOEXEC)?;
    let add = user(EventFlags::ADD | EventFlags::CLEAR, UserFlags::empty());
    let mut none: [std::mem::MaybeUninit<kqueue::Event>; 0] = [];
    // SAFETY: a user event names no descriptor.
    unsafe { kqueue::kevent(&kq, &[add], &mut none, Some(std::time::Duration::ZERO)) }?;
    Ok(kq)
}

#[cfg(target_vendor = "apple")]
pub(crate) fn fire_user_event(kq: &OwnedFd) {
    use rustix::event::kqueue::{self, EventFlags, UserFlags};
    let fire = user(EventFlags::empty(), UserFlags::TRIGGER);
    let mut none: [std::mem::MaybeUninit<kqueue::Event>; 0] = [];
    // SAFETY: as in `user_event`. A failure leaves the next backstop to find the work.
    let _ = unsafe { kqueue::kevent(kq, &[fire], &mut none, Some(std::time::Duration::ZERO)) };
}

/// Takes a fired event, so the kqueue polls quiet until the next fire.
#[cfg(target_vendor = "apple")]
pub(crate) fn take_user_event(kq: &OwnedFd) {
    use rustix::event::kqueue;
    let mut sink = [std::mem::MaybeUninit::<kqueue::Event>::uninit(); 1];
    // SAFETY: as in `user_event`.
    let _ = unsafe { kqueue::kevent(kq, &[], &mut sink, Some(std::time::Duration::ZERO)) };
}

#[cfg(target_vendor = "apple")]
fn user(
    flags: rustix::event::kqueue::EventFlags,
    user_flags: rustix::event::kqueue::UserFlags,
) -> rustix::event::kqueue::Event {
    use rustix::event::kqueue::{Event, EventFilter, UserDefinedFlags};
    let filter =
        EventFilter::User { ident: 1, flags: user_flags, user_flags: UserDefinedFlags::new(0) };
    Event::new(filter, flags, std::ptr::null_mut())
}
