//! The group's bell, whose wait stays in flight on the queue. Its count latches a ring that lands
//! before the wait begins. An eventfd read on Linux and Android. On Apple targets a kqueue of its
//! own with an `EVFILT_USER` event, polled for readable, as stein-io's driver wakes there.

use std::os::fd::{AsRawFd, OwnedFd, RawFd};

use rustix::io::Errno;
use stein_io::queue;

pub(crate) struct EventBell {
    fd: OwnedFd,
}

impl EventBell {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn new() -> Result<EventBell, Errno> {
        use rustix::event::{EventfdFlags, eventfd};
        let fd = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?;
        Ok(EventBell { fd })
    }

    #[cfg(target_vendor = "apple")]
    pub(crate) fn new() -> Result<EventBell, Errno> {
        Ok(EventBell { fd: crate::sys::user_event()? })
    }

    pub(crate) fn raw(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// The op that lands once the bell rang. Linux reads the count into `word`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn wait(&self, word: &mut [u8; 8]) -> queue::Op {
        let fd = queue::Fd::Raw(self.raw());
        queue::Op::Read { fd, mem: crate::sys::word(word), at: queue::POSITION }
    }

    /// The op that lands once the bell rang. Apple polls, `word` stays unused.
    #[cfg(target_vendor = "apple")]
    pub(crate) fn wait(&self, _word: &mut [u8; 8]) -> queue::Op {
        let fd = queue::Fd::Raw(self.raw());
        queue::Op::Poll { fd, events: libc::POLLIN as u32, multi: false }
    }

    /// Takes the rings a landed wait answered, so the next wait waits for a new one. The read
    /// took them on Linux.
    pub(crate) fn heard(&self) {
        #[cfg(target_vendor = "apple")]
        crate::sys::take_user_event(&self.fd);
    }

    pub(crate) fn ring(&self) {
        // A full counter is rung already, and a failed write leaves the next
        // backstop to find the work.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let _ = rustix::io::write(&self.fd, &1u64.to_ne_bytes());
        #[cfg(target_vendor = "apple")]
        crate::sys::fire_user_event(&self.fd);
    }
}
