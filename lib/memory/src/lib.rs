//! Region allocators for a core [`Pool`](profluens_core::memory::Pool), outside core since they are
//! syscalls. Off Linux there are no huge pages, mapping names or udmabufs. `HUGE` maps plain pages,
//! naming does nothing and the udmabuf device refuses.

pub mod error;
pub mod mmap;
pub mod name;
pub mod smaps;
#[cfg(target_os = "linux")]
pub mod udmabuf;
#[cfg(not(target_os = "linux"))]
#[path = "udmabuf_none.rs"]
pub mod udmabuf;

pub use error::MemoryError;
