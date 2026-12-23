//! A many-shot receive on the readiness backend with the OS page size told as `PAGE`.
#![cfg(target_os = "linux")]
#![allow(clippy::disallowed_methods, clippy::disallowed_types, unsafe_code)]

use std::time::{Duration, Instant};

use profluens_core::buffer::{Buffer, BufferFlags};
use profluens_core::id::{ElementId, FormatId};
use profluens_core::io::{Completion, IoResult, Op, OpId, Reactor, Submission};
use profluens_core::memory::Pool;
use profluens_core::time::Timestamp;
use profluens_reactor::{OsReactor, Want};

const PAGE: libc::c_long = 16_384;

/// Stands in for libc's, which stein-io asks for the page size.
#[unsafe(no_mangle)]
pub extern "C" fn sysconf(name: libc::c_int) -> libc::c_long {
    if name == libc::_SC_PAGESIZE {
        return PAGE;
    }
    type Real = unsafe extern "C" fn(libc::c_int) -> libc::c_long;
    // SAFETY: libc's own `sysconf`, the next one after this.
    unsafe {
        let real = libc::dlsym(libc::RTLD_NEXT, c"sysconf".as_ptr());
        std::mem::transmute::<*mut libc::c_void, Real>(real)(name)
    }
}

fn wait(reactor: &mut OsReactor, seen: &mut Vec<Completion>, op: OpId) -> Completion {
    let start = Instant::now();
    loop {
        if let Some(at) = seen.iter().position(|done| done.op == op) {
            return seen.remove(at);
        }
        assert!(start.elapsed() < Duration::from_secs(5), "{op:?} never completed");
        let mut out = Vec::new();
        reactor.run_once(&mut out);
        seen.extend(out.into_iter().map(|(_, done)| done));
        reactor.park(Duration::from_millis(5));
    }
}

/// Eight sockets, as one heap block may land on a large page by luck.
fn receives_a_datagram_on_each_socket() {
    let mut reactor = OsReactor::on(Want::READINESS).expect("epoll");
    let pool = Pool::new(2048);
    let mut seen = Vec::new();
    let sender = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
    for socket in 0..8u64 {
        let first = socket * 3;
        let submit = |reactor: &mut OsReactor, op: u64, kind: Op, buf: Option<Buffer>| {
            let op = OpId(op);
            reactor.submit(
                &mut vec![Submission { op, element: ElementId(1), kind, buf, user: 0, fd: None }],
                &[],
            );
            op
        };
        let addr = "127.0.0.1:0".parse().expect("addr");
        let bind = submit(&mut reactor, first, Op::Bind { addr }, None);
        let IoResult::Socket { handle, addr } = wait(&mut reactor, &mut seen, bind).result else {
            panic!("bind")
        };
        let buf = Buffer {
            memory: pool.acquire(),
            pts: Timestamp::NONE,
            dts: Timestamp::NONE,
            duration: Timestamp::NONE,
            flags: BufferFlags::empty(),
            format: FormatId(0),
            sync: None,
        };
        let lend = submit(&mut reactor, first + 1, Op::Lend { handle }, Some(buf));
        submit(&mut reactor, first + 2, Op::RecvMany { handle }, None);
        sender.send_to(b"rtp", addr).expect("send");
        let result = wait(&mut reactor, &mut seen, lend).result;
        assert!(matches!(result, IoResult::Datagram { len: 3, .. }), "{result:?}");
    }
}

#[test]
fn a_lent_buffer_is_filled_with_pages_of_16_kib() {
    receives_a_datagram_on_each_socket();
}
