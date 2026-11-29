//! udmabuf off Linux, where DMA-buf has no equivalent. The device always refuses, so code that
//! falls back without one builds and runs unchanged.

use std::os::unix::io::RawFd;

use profluens_core::memory::{Allocator, Memory};

use crate::error::MemoryError;
use crate::mmap::page_size;

/// Never made, [`device`] refuses.
pub struct Udmabuf {
    never: std::convert::Infallible,
}

pub fn device() -> Result<&'static Udmabuf, MemoryError> {
    Err(MemoryError::Unsupported)
}

pub fn align() -> usize {
    page_size()
}

impl Udmabuf {
    pub fn allocator(&'static self) -> Allocator {
        match self.never {}
    }

    pub fn last_error(&self) -> Option<MemoryError> {
        match self.never {}
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dmabuf {
    pub fd: RawFd,
    pub offset: usize,
    pub size: usize,
}

impl Dmabuf {
    pub fn of(_memory: &Memory) -> Result<Dmabuf, MemoryError> {
        Err(MemoryError::NotDmabuf)
    }

    pub fn dup(&self) -> Result<RawFd, MemoryError> {
        Err(MemoryError::Unsupported)
    }
}

pub fn sync_write(_fd: RawFd, _start: bool) -> Result<(), MemoryError> {
    Err(MemoryError::Unsupported)
}
