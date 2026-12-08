//! The shared backend suite in `suite/` on the readiness backend, epoll or kqueue on Apple.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use profluens_core::io::{Reactor, ReactorFactory};
use profluens_reactor::Want;

#[cfg(target_os = "linux")]
const NAME: &str = "epoll";
#[cfg(not(target_os = "linux"))]
const NAME: &str = "kqueue";
const WANT: Want = Want::READINESS;

fn make() -> Box<dyn Reactor> {
    Box::new(profluens_reactor::OsReactor::on(WANT).expect(NAME))
}

/// Reads of each file one at a time in submission order, whatever the storage.
fn make_in_order() -> Box<dyn Reactor> {
    let mut r = profluens_reactor::OsReactor::on(WANT).expect(NAME);
    r.set_reads(profluens_reactor::Reads::InOrder);
    Box::new(r)
}

/// Reads of each file as many at once as asked, whatever the storage.
fn make_free() -> Box<dyn Reactor> {
    let mut r = profluens_reactor::OsReactor::on(WANT).expect(NAME);
    r.set_reads(profluens_reactor::Reads::Free);
    Box::new(r)
}

fn make_files() -> Box<dyn Reactor> {
    Box::new(profluens_reactor::OsReactor::files(WANT, 32).expect(NAME))
}

fn factory() -> ReactorFactory {
    profluens_reactor::factory_on(WANT)
}

#[path = "suite/contract.rs"]
mod contract;
#[path = "suite/os.rs"]
mod os;
#[path = "suite/queue.rs"]
mod queue;
#[path = "suite/wake.rs"]
mod wake;
