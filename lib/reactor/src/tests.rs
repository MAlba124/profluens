//! Teardown and cancel refusal under injected faults, on every backend of the target.
#![allow(clippy::disallowed_methods)]

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use profluens_core::buffer::{Buffer, BufferFlags};
use profluens_core::id::{ElementId, FormatId};
use profluens_core::io::{Completion, Handle, IoError, IoResult, Op, OpId, Reactor, Submission};
#[cfg(target_os = "linux")]
use profluens_core::io::{Name, OpenMode};
use profluens_core::memory::Pool;
use profluens_core::time::Timestamp;

#[cfg(target_os = "linux")]
use crate::ReadPunting;
use crate::{OsReactor, Want};

const PATIENCE: Duration = Duration::from_secs(10);
#[cfg(target_os = "linux")]
const BACKENDS: &[Want] = &[Want::Uring, Want::Epoll];
#[cfg(not(target_os = "linux"))]
const BACKENDS: &[Want] = &[Want::READINESS];

fn loopback() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
}

fn bare(pool: &Pool) -> Buffer {
    let mut memory = pool.acquire();
    memory.set_len(0);
    Buffer {
        memory,
        pts: Timestamp::NONE,
        dts: Timestamp::NONE,
        duration: Timestamp::NONE,
        flags: BufferFlags::empty(),
        format: FormatId(0),
        sync: None,
    }
}

fn one(r: &mut OsReactor, op: u64, kind: Op, buf: Option<Buffer>) {
    one_owning(r, op, kind, buf, None);
}

fn one_owning(
    r: &mut OsReactor,
    op: u64,
    kind: Op,
    buf: Option<Buffer>,
    fd: Option<std::os::fd::OwnedFd>,
) {
    let mut subs =
        vec![Submission { op: OpId(op), element: ElementId(1), kind, buf, user: op, fd }];
    r.submit(&mut subs, &[]);
}

fn wait(r: &mut OsReactor, seen: &mut Vec<Completion>, op: u64) -> Completion {
    let (start, mut out) = (Instant::now(), Vec::new());
    loop {
        if let Some(i) = seen.iter().position(|c| c.op == OpId(op)) {
            return seen.remove(i);
        }
        assert!(start.elapsed() < PATIENCE, "op {op} never completed");
        r.run_once(&mut out);
        seen.extend(out.drain(..).map(|(_, c)| c));
        r.park(Duration::from_millis(5));
    }
}

fn bound(r: &mut OsReactor, seen: &mut Vec<Completion>, op: u64) -> (Handle, SocketAddr) {
    one(r, op, Op::Bind { addr: loopback() }, None);
    match wait(r, seen, op).result {
        IoResult::Socket { handle, addr } => (handle, addr),
        other => panic!("bind gave {other:?}"),
    }
}

/// Drop a reactor with a receive on the queue. The buffers still out after and how long it took.
fn torn_down(want: Want, drain_fails: bool) -> (u64, Duration) {
    let pool = Pool::new(2048);
    let mut r = OsReactor::on(want).expect("the backend");
    let mut seen = Vec::new();
    let (sock, _) = bound(&mut r, &mut seen, 1);
    one(&mut r, 2, Op::Recv { handle: sock }, Some(bare(&pool)));
    r.park(Duration::ZERO);
    assert_eq!(pool.in_use().0, 1);
    r.faults.drain_fails = drain_fails;
    let start = Instant::now();
    drop(r);
    (pool.in_use().0, start.elapsed())
}

#[test]
fn a_drained_teardown_frees_and_a_failed_one_keeps_what_the_kernel_may_use() {
    for &want in BACKENDS {
        let (out, _) = torn_down(want, false);
        assert_eq!(out, 0, "{want:?}: a drained queue gives the receive's buffer back");
        let (out, took) = torn_down(want, true);
        assert_eq!(out, 1, "{want:?}: the kernel may still write the buffer, so it stays out");
        assert!(took < Duration::from_secs(1), "{want:?}: the queue's drop waited again, {took:?}");
    }
}

/// What a group's teardown left after its bell rang, the bell's wait armed again and owed to the
/// kernel with nothing else on the queue. Only a ring lands it, so a park sleeps its whole nap.
#[test]
fn a_bell_wait_owed_to_the_kernel_leaves_the_reactor_idle() {
    for &want in BACKENDS {
        let mut reactor = OsReactor::on(want).expect("the backend");
        reactor.ensure_pool_bell();
        assert!(reactor.bell_flying && reactor.queued, "{want:?}: the bell's wait is owed");
        assert_eq!(reactor.file_flying, 0, "{want:?}");
        assert_eq!(reactor.file_active_ops, 0, "{want:?}");
        assert!(reactor.is_idle(), "{want:?}: an owed bell wait completes only on a ring");
        let mut out = Vec::new();
        reactor.run_once(&mut out);
        assert!(out.is_empty() && reactor.is_idle(), "{want:?}: and stays idle across a pass");
    }
}

#[test]
fn a_refused_cancel_is_asked_again_and_the_receive_ends() {
    for &want in BACKENDS {
        let pool = Pool::new(2048);
        let mut r = OsReactor::on(want).expect("the backend");
        let mut seen = Vec::new();
        let (sock, _) = bound(&mut r, &mut seen, 1);
        one(&mut r, 2, Op::Recv { handle: sock }, Some(bare(&pool)));
        r.park(Duration::ZERO);
        r.faults.refuse_cancels = 1;
        one(&mut r, 3, Op::Cancel { target: OpId(2) }, None);
        assert_eq!(r.faults.refuse_cancels, 0, "{want:?}: the cancel was asked");
        let c = wait(&mut r, &mut seen, 2);
        assert_eq!(c.result, IoResult::Cancelled, "{want:?}");
        assert!(c.buf.is_some(), "{want:?}: the buffer rides back");
    }
}

#[test]
fn a_second_cancel_after_a_refused_one_is_asked() {
    for &want in BACKENDS {
        let pool = Pool::new(2048);
        let mut r = OsReactor::on(want).expect("the backend");
        let mut seen = Vec::new();
        let (sock, _) = bound(&mut r, &mut seen, 1);
        one(&mut r, 2, Op::Recv { handle: sock }, Some(bare(&pool)));
        r.park(Duration::ZERO);
        r.faults.refuse_cancels = 1;
        let twice = vec![
            Submission {
                op: OpId(3),
                element: ElementId(1),
                kind: Op::Cancel { target: OpId(2) },
                buf: None,
                user: 3,
                fd: None,
            },
            Submission {
                op: OpId(4),
                element: ElementId(1),
                kind: Op::Cancel { target: OpId(2) },
                buf: None,
                user: 4,
                fd: None,
            },
        ];
        let mut subs = twice;
        r.submit(&mut subs, &[]);
        assert_eq!(wait(&mut r, &mut seen, 2).result, IoResult::Cancelled, "{want:?}");
    }
}

#[test]
fn a_dry_receive_whose_cancel_was_refused_ends_dry() {
    for &want in BACKENDS {
        let pool = Pool::new(2048);
        let mut r = OsReactor::on(want).expect("the backend");
        let mut seen = Vec::new();
        let (sock, addr) = bound(&mut r, &mut seen, 1);
        one(&mut r, 2, Op::Lend { handle: sock }, Some(bare(&pool)));
        one(&mut r, 3, Op::RecvMany { handle: sock }, None);
        r.park(Duration::ZERO);
        r.faults.refuse_cancels = 1;
        let tx = UdpSocket::bind(loopback()).expect("bind");
        tx.send_to(b"last", addr).expect("send");
        let c = wait(&mut r, &mut seen, 2);
        assert!(matches!(c.result, IoResult::Datagram { len: 4, .. }), "{want:?} {:?}", c.result);
        assert_eq!(r.faults.refuse_cancels, 0, "{want:?}: the dry cancel was asked");
        assert_eq!(wait(&mut r, &mut seen, 3).result, IoResult::Err(IoError::Dry), "{want:?}");
    }
}

#[cfg(target_os = "linux")]
fn open_file(
    reactor: &mut OsReactor,
    seen: &mut Vec<Completion>,
    op_id: u64,
    path: &std::path::Path,
    mode: OpenMode,
) -> Handle {
    let bytes = path.as_os_str().as_encoded_bytes();
    let name = Name { off: 0, len: bytes.len() as u32 };
    let mut subs = vec![Submission {
        op: OpId(op_id),
        element: ElementId(1),
        kind: Op::Open { path: name, mode },
        buf: None,
        user: op_id,
        fd: None,
    }];
    reactor.submit(&mut subs, bytes);
    match wait(reactor, seen, op_id).result {
        IoResult::File { handle, .. } => handle,
        other => panic!("open gave {other:?}"),
    }
}

#[cfg(target_os = "linux")]
fn test_dir() -> std::path::PathBuf {
    let dir = std::env::var_os("PF_REACTOR_TEST_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[cfg(target_os = "linux")]
#[test]
fn warm_cached_reads_complete_inline_with_nowait() {
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;

    let fixture = test_dir().join(format!("pf-reactor-warm-{}.bin", std::process::id()));
    let payload: Vec<u8> = (0..16 * 1024u32).map(|index| (index % 251) as u8).collect();
    std::fs::write(&fixture, &payload).expect("write fixture");
    let probe_file = std::fs::File::open(&fixture).expect("open fixture");
    let storage =
        crate::disk::probe_storage(probe_file.as_fd(), probe_file.metadata().expect("meta").dev());
    drop(probe_file);
    let pool = Pool::new(4096);
    let mut reactor = OsReactor::on(Want::Uring).expect("uring");
    let mut seen = Vec::new();
    let handle = open_file(&mut reactor, &mut seen, 1, &fixture, OpenMode::Read);
    for round in 0..8u64 {
        let offset = (round % 4) * 4096;
        let op_id = 10 + round;
        one(&mut reactor, op_id, Op::Read { handle, offset, at: 0, len: 4096 }, Some(bare(&pool)));
        let comp = wait(&mut reactor, &mut seen, op_id);
        assert_eq!(comp.result, IoResult::Ok(4096));
        let buf = comp.buf.expect("read buffer");
        assert_eq!(buf.memory.data(), &payload[offset as usize..offset as usize + 4096]);
    }
    let stats = reactor.punt_stats();
    if storage.nowait {
        assert!(stats.nowait_hits >= 4, "expected inline hits, got {stats:?}");
        assert_eq!(stats.nowait_unsupported, 0);
    } else {
        assert_eq!(stats.nowait_hits, 0, "expected punted fallback on non-nowait storage");
        assert_eq!(stats.punted_direct, 8);
    }
    let _ = std::fs::remove_file(&fixture);
}

#[cfg(target_os = "linux")]
#[test]
fn partial_cache_boundary_read_returns_full_range_without_false_eof() {
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::fs::MetadataExt;

    const TMPFS_MAGIC: i64 = 0x0102_1994;
    const HALF: usize = 2 * 1024 * 1024;
    const READ_LEN: usize = 128 * 1024;
    const READ_OFF: usize = HALF - 64 * 1024;

    let fixture = test_dir().join(format!("pf-reactor-partial-{}.bin", std::process::id()));
    let payload: Vec<u8> = (0..(HALF * 2) as u32).map(|index| (index % 239) as u8).collect();
    std::fs::write(&fixture, &payload).expect("write fixture");
    let file = std::fs::File::open(&fixture).expect("open fixture");
    file.sync_all().expect("sync fixture");
    let storage = crate::disk::probe_storage(file.as_fd(), file.metadata().expect("meta").dev());
    #[allow(clippy::unnecessary_cast)]
    let is_tmpfs = rustix::fs::fstatfs(&file).is_ok_and(|stat| stat.f_type as i64 == TMPFS_MAGIC);
    // Warm the full 4 MiB file, then evict the upper 2 MiB folio so the read crosses resident
    // into non-resident pages.
    let mut sink = vec![0u8; 64 * 1024];
    let chunk_len = sink.len();
    for chunk in 0..(payload.len() / chunk_len) {
        std::os::unix::fs::FileExt::read_exact_at(&file, &mut sink, (chunk * chunk_len) as u64)
            .expect("warm");
    }
    crate::fadvise(file.as_raw_fd(), HALF as u64, HALF as u64, crate::POSIX_FADV_DONTNEED)
        .expect("fadvise dontneed");
    drop(file);

    let pool = Pool::new(READ_LEN);
    let mut reactor = OsReactor::on(Want::Uring).expect("uring");
    let mut seen = Vec::new();
    let handle = open_file(&mut reactor, &mut seen, 1, &fixture, OpenMode::Random);
    one(
        &mut reactor,
        2,
        Op::Read { handle, offset: READ_OFF as u64, at: 0, len: READ_LEN as u32 },
        Some(bare(&pool)),
    );
    let comp = wait(&mut reactor, &mut seen, 2);
    assert_eq!(comp.result, IoResult::Ok(READ_LEN));
    let buf = comp.buf.expect("read buffer");
    assert_eq!(buf.memory.data(), &payload[READ_OFF..READ_OFF + READ_LEN]);
    let stats = reactor.punt_stats();
    if storage.nowait && !is_tmpfs {
        assert!(stats.nowait_partials >= 1, "expected a real partial cache hit, got {stats:?}");
    }
    let _ = std::fs::remove_file(&fixture);
}

#[cfg(target_os = "linux")]
#[test]
fn deterministic_partial_nowait_continuation_and_error_prefix_preservation() {
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;

    let fixture = test_dir().join(format!("pf-reactor-partial-det-{}.bin", std::process::id()));
    let payload: Vec<u8> = (0..16 * 1024u32).map(|index| (index % 211) as u8).collect();
    std::fs::write(&fixture, &payload).expect("write fixture");
    let probe_file = std::fs::File::open(&fixture).expect("open fixture");
    let storage =
        crate::disk::probe_storage(probe_file.as_fd(), probe_file.metadata().expect("meta").dev());
    drop(probe_file);
    if !storage.nowait {
        let _ = std::fs::remove_file(&fixture);
        return;
    }

    let pool = Pool::new(16 * 1024);
    let mut reactor = OsReactor::on(Want::Uring).expect("uring");
    let mut seen = Vec::new();
    let handle = open_file(&mut reactor, &mut seen, 1, &fixture, OpenMode::Read);

    // Part 1: forced short nowait completes the remainder on a worker and counts as partial.
    reactor.faults.short_nowait_bytes = Some(4096);
    one(&mut reactor, 2, Op::Read { handle, offset: 0, at: 0, len: 16 * 1024 }, Some(bare(&pool)));
    let comp = wait(&mut reactor, &mut seen, 2);
    assert_eq!(comp.result, IoResult::Ok(16 * 1024));
    assert_eq!(comp.buf.expect("buf").memory.data(), payload.as_slice());
    assert_eq!(reactor.punt_stats().nowait_partials, 1);

    // Part 2: forced short nowait whose worker continuation hits EIO preserves the copied prefix.
    let second = open_file(&mut reactor, &mut seen, 3, &fixture, OpenMode::Read);
    reactor.faults.refuse_retry_errno = Some(rustix::io::Errno::IO);
    one(
        &mut reactor,
        4,
        Op::Read { handle: second, offset: 0, at: 0, len: 16 * 1024 },
        Some(bare(&pool)),
    );
    let comp = wait(&mut reactor, &mut seen, 4);
    assert_eq!(comp.result, IoResult::Ok(4096));
    let buf = comp.buf.expect("buf");
    assert_eq!(buf.memory.len(), 4096);
    assert_eq!(buf.memory.data(), &payload[..4096]);
    assert_eq!(reactor.punt_stats().nowait_partials, 2);
    let _ = std::fs::remove_file(&fixture);
}

#[cfg(target_os = "linux")]
#[test]
fn empty_read_updates_buffer_len_to_at_offset() {
    let fixture = test_dir().join(format!("pf-reactor-empty-read-{}.bin", std::process::id()));
    std::fs::write(&fixture, b"0123456789abcdef").expect("write fixture");
    let pool = Pool::new(64);
    for &want in BACKENDS {
        let mut reactor = OsReactor::on(want).expect("backend");
        let mut seen = Vec::new();
        let handle = open_file(&mut reactor, &mut seen, 1, &fixture, OpenMode::Read);
        let mut buf = bare(&pool);
        buf.memory.set_len(32);
        one(&mut reactor, 2, Op::Read { handle, offset: 0, at: 8, len: 0 }, Some(buf));
        let comp = wait(&mut reactor, &mut seen, 2);
        assert_eq!(comp.result, IoResult::Ok(0), "{want:?}");
        assert_eq!(
            comp.buf.expect("buf").memory.len(),
            8,
            "{want:?}: stale length must be cleared"
        );
    }
    let _ = std::fs::remove_file(&fixture);
}

#[cfg(target_os = "linux")]
#[test]
fn simulated_nowait_eopnotsupp_latches_always_on_slot_and_device() {
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;

    let fixture = test_dir().join(format!("pf-reactor-eopnotsupp-{}.bin", std::process::id()));
    let payload: Vec<u8> = (0..8192u32).map(|index| (index % 199) as u8).collect();
    std::fs::write(&fixture, &payload).expect("write fixture");
    let probe_file = std::fs::File::open(&fixture).expect("open fixture");
    let storage =
        crate::disk::probe_storage(probe_file.as_fd(), probe_file.metadata().expect("meta").dev());
    drop(probe_file);
    if !storage.nowait {
        let _ = std::fs::remove_file(&fixture);
        return;
    }

    let pool = Pool::new(4096);
    let mut reactor = OsReactor::on(Want::Uring).expect("uring");
    reactor.faults.refuse_nowait = true;
    let mut seen = Vec::new();
    let first = open_file(&mut reactor, &mut seen, 1, &fixture, OpenMode::Read);
    // Open a sibling handle BEFORE the first read hits EOPNOTSUPP to verify sibling latching.
    let sibling = open_file(&mut reactor, &mut seen, 2, &fixture, OpenMode::Read);
    for round in 0..3u64 {
        let op_id = 10 + round;
        one(
            &mut reactor,
            op_id,
            Op::Read { handle: first, offset: 0, at: 0, len: 4096 },
            Some(bare(&pool)),
        );
        let comp = wait(&mut reactor, &mut seen, op_id);
        assert_eq!(comp.result, IoResult::Ok(4096));
        assert_eq!(comp.buf.expect("buf").memory.data(), &payload[..4096]);
    }
    one(
        &mut reactor,
        15,
        Op::Read { handle: sibling, offset: 0, at: 0, len: 4096 },
        Some(bare(&pool)),
    );
    let comp = wait(&mut reactor, &mut seen, 15);
    assert_eq!(comp.result, IoResult::Ok(4096));

    let third = open_file(&mut reactor, &mut seen, 3, &fixture, OpenMode::Random);
    for round in 0..2u64 {
        let op_id = 20 + round;
        one(
            &mut reactor,
            op_id,
            Op::Read { handle: third, offset: 4096, at: 0, len: 4096 },
            Some(bare(&pool)),
        );
        let comp = wait(&mut reactor, &mut seen, op_id);
        assert_eq!(comp.result, IoResult::Ok(4096));
        assert_eq!(comp.buf.expect("buf").memory.data(), &payload[4096..8192]);
    }
    let stats = reactor.punt_stats();
    assert_eq!(stats.nowait_unsupported, 1, "only first read probes nowait ({stats:?})");
    assert_eq!(
        stats.punted_direct, 5,
        "later reads on all three handles punt directly ({stats:?})"
    );
    let _ = std::fs::remove_file(&fixture);
}

#[cfg(target_os = "linux")]
#[test]
fn an_open_that_never_reads_hands_its_device_probe_to_a_later_one() {
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;

    let fixture = test_dir().join(format!("pf-reactor-idle-probe-{}.bin", std::process::id()));
    std::fs::write(&fixture, vec![7u8; 4096]).expect("write fixture");
    let probe_file = std::fs::File::open(&fixture).expect("open fixture");
    let file_dev = probe_file.metadata().expect("meta").dev();
    let storage = crate::disk::probe_storage(probe_file.as_fd(), file_dev);
    drop(probe_file);
    if !storage.nowait {
        let _ = std::fs::remove_file(&fixture);
        return;
    }

    let pool = Pool::new(4096);
    let mut reactor = OsReactor::on(Want::Uring).expect("uring");
    let mut seen = Vec::new();
    let token = |reactor: &OsReactor, handle| reactor.slot(handle).expect("slot").device_probe;
    let idle = open_file(&mut reactor, &mut seen, 1, &fixture, OpenMode::Random);
    assert_ne!(token(&reactor, idle), 0, "the first open holds the probe");
    let mut taker = None;
    for op_id in 2..40u64 {
        let handle = open_file(&mut reactor, &mut seen, op_id, &fixture, OpenMode::Random);
        if token(&reactor, handle) != 0 {
            taker = Some(handle);
            break;
        }
    }
    let taker = taker.expect("a later open takes the probe the idle one sits on");

    // A probe read holds the probe while it flies, and one that fails lets go of it.
    let read_op = Op::Read { handle: taker, offset: 0, at: 0, len: 4096 };
    reactor.faults.refuse_nowait_errno = Some(rustix::io::Errno::IO);
    one(&mut reactor, 45, read_op, Some(bare(&pool)));
    assert_eq!(reactor.devices.probe_reads(file_dev), 1);
    assert!(matches!(wait(&mut reactor, &mut seen, 45).result, IoResult::Err(_)));
    assert_eq!(reactor.devices.probe_reads(file_dev), 0);
    assert_ne!(token(&reactor, taker), 0, "still its to retry");
    reactor.faults.refuse_nowait_errno = None;

    let mut read = |reactor: &mut OsReactor, op_id, handle| {
        one(reactor, op_id, Op::Read { handle, offset: 0, at: 0, len: 4096 }, Some(bare(&pool)));
        assert_eq!(wait(reactor, &mut seen, op_id).result, IoResult::Ok(4096));
    };
    read(&mut reactor, 50, idle);
    let stats = reactor.punt_stats();
    assert_eq!((stats.punted_direct, stats.nowait_hits + stats.nowait_misses), (1, 0));
    assert_eq!(token(&reactor, idle), 0, "it no longer thinks it probes");
    read(&mut reactor, 51, taker);
    let stats = reactor.punt_stats();
    assert_eq!((stats.punted_direct, stats.nowait_hits + stats.nowait_misses), (1, 1));
    let _ = std::fs::remove_file(&fixture);
}

#[cfg(target_os = "linux")]
#[test]
fn a_miss_of_another_open_leaves_a_device_probe_to_its_holder() {
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;

    let fixture = test_dir().join(format!("pf-reactor-sibling-miss-{}.bin", std::process::id()));
    std::fs::write(&fixture, vec![7u8; 4096]).expect("write fixture");
    let probe_file = std::fs::File::open(&fixture).expect("open fixture");
    let file_dev = probe_file.metadata().expect("meta").dev();
    let storage = crate::disk::probe_storage(probe_file.as_fd(), file_dev);
    drop(probe_file);
    if !storage.nowait {
        let _ = std::fs::remove_file(&fixture);
        return;
    }

    let pool = Pool::new(4096);
    let mut reactor = OsReactor::on(Want::Uring).expect("uring");
    let mut seen = Vec::new();
    let holder = open_file(&mut reactor, &mut seen, 1, &fixture, OpenMode::Random);
    let token = reactor.slot(holder).expect("slot").device_probe;
    assert_ne!(token, 0, "the first open holds the probe");
    // One read in order tries inline whatever the device is, and holds no probe.
    let sibling = open_file(&mut reactor, &mut seen, 2, &fixture, OpenMode::Read);
    assert_eq!(reactor.slot(sibling).expect("slot").device_probe, 0);
    reactor.faults.refuse_nowait_errno = Some(rustix::io::Errno::AGAIN);
    for (op_id, handle, misses, lapsed) in [(3, sibling, 1, false), (4, holder, 2, true)] {
        let read_op = Op::Read { handle, offset: 0, at: 0, len: 4096 };
        one(&mut reactor, op_id, read_op, Some(bare(&pool)));
        assert_eq!(wait(&mut reactor, &mut seen, op_id).result, IoResult::Ok(4096));
        assert_eq!(reactor.punt_stats().nowait_misses, misses);
        assert_eq!(reactor.devices.probe_lapsed(file_dev, token), lapsed, "op {op_id}");
    }
    let _ = std::fs::remove_file(&fixture);
}

#[cfg(target_os = "linux")]
#[test]
fn invalid_read_einval_does_not_disable_nowait_on_device() {
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;

    let fixture = test_dir().join(format!("pf-reactor-einval-{}.bin", std::process::id()));
    let payload: Vec<u8> = (0..8192u32).map(|index| (index % 181) as u8).collect();
    std::fs::write(&fixture, &payload).expect("write fixture");
    let probe_file = std::fs::File::open(&fixture).expect("open fixture");
    let storage =
        crate::disk::probe_storage(probe_file.as_fd(), probe_file.metadata().expect("meta").dev());
    drop(probe_file);
    if !storage.nowait {
        let _ = std::fs::remove_file(&fixture);
        return;
    }

    let pool = Pool::new(4096);
    let mut reactor = OsReactor::on(Want::Uring).expect("uring");
    let mut seen = Vec::new();
    let first = open_file(&mut reactor, &mut seen, 1, &fixture, OpenMode::Read);
    reactor.faults.refuse_nowait_errno = Some(rustix::io::Errno::INVAL);
    reactor.faults.refuse_retry_errno = Some(rustix::io::Errno::INVAL);
    one(
        &mut reactor,
        2,
        Op::Read { handle: first, offset: 0, at: 0, len: 4096 },
        Some(bare(&pool)),
    );
    let comp = wait(&mut reactor, &mut seen, 2);
    assert_eq!(comp.result, IoResult::Err(IoError::Os(libc::EINVAL)));
    assert_eq!(reactor.punt_stats().nowait_unsupported, 0);

    // Clear faults: a newly opened handle on the same device must still support NOWAIT.
    reactor.faults.refuse_nowait_errno = None;
    reactor.faults.refuse_retry_errno = None;
    let second = open_file(&mut reactor, &mut seen, 3, &fixture, OpenMode::Read);
    one(
        &mut reactor,
        4,
        Op::Read { handle: second, offset: 0, at: 0, len: 4096 },
        Some(bare(&pool)),
    );
    let comp = wait(&mut reactor, &mut seen, 4);
    assert_eq!(comp.result, IoResult::Ok(4096));
    assert!(reactor.punt_stats().nowait_hits >= 1);
    let _ = std::fs::remove_file(&fixture);
}

#[cfg(target_os = "linux")]
#[test]
fn readiness_file_ops_run_on_background_pool_without_blocking_submit() {
    let fixture = test_dir().join(format!("pf-reactor-pool-{}.bin", std::process::id()));
    let payload = b"async readiness file pool payload";
    std::fs::write(&fixture, payload).expect("write fixture");
    let pool = Pool::new(128);
    for mut reactor in [
        OsReactor::on(Want::READINESS).expect("readiness"),
        OsReactor::files(Want::READINESS, 64).expect("readiness files"),
    ] {
        let mut seen = Vec::new();
        let handle = open_file(&mut reactor, &mut seen, 1, &fixture, OpenMode::Read);
        one(&mut reactor, 2, Op::Read { handle, offset: 0, at: 0, len: 64 }, Some(bare(&pool)));
        assert!(!reactor.is_idle(), "read must be flying asynchronously after submit");
        let comp = wait(&mut reactor, &mut seen, 2);
        assert_eq!(comp.result, IoResult::Ok(payload.len()));
        assert_eq!(comp.buf.expect("buf").memory.data(), payload);
        one(&mut reactor, 3, Op::Close { handle }, None);
        assert_eq!(wait(&mut reactor, &mut seen, 3).result, IoResult::Ok(0));
    }
    let _ = std::fs::remove_file(&fixture);
}

#[cfg(target_os = "linux")]
#[test]
fn punting_always_mode_bypasses_nowait() {
    let fixture = test_dir().join(format!("pf-reactor-always-{}.bin", std::process::id()));
    let payload = [0x5Au8; 4096];
    std::fs::write(&fixture, payload).expect("write fixture");
    let pool = Pool::new(4096);
    let mut reactor = OsReactor::on(Want::Uring).expect("uring");
    reactor.set_punting(ReadPunting::Always);
    let mut seen = Vec::new();
    let handle = open_file(&mut reactor, &mut seen, 1, &fixture, OpenMode::Read);
    for round in 0..4u64 {
        let op_id = 10 + round;
        one(
            &mut reactor,
            op_id,
            Op::Read { handle, offset: 0, at: 0, len: 4096 },
            Some(bare(&pool)),
        );
        let comp = wait(&mut reactor, &mut seen, op_id);
        assert_eq!(comp.result, IoResult::Ok(4096));
    }
    let stats = reactor.punt_stats();
    assert_eq!(stats.nowait_hits, 0);
    assert_eq!(stats.nowait_misses, 0);
    assert_eq!(stats.punted_direct, 4);
    let _ = std::fs::remove_file(&fixture);
}

#[cfg(target_os = "linux")]
#[test]
fn cancelled_file_read_does_not_force_parallel_punt_on_next_large_read() {
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;

    const LARGE_READ: usize = 32 * 1024;
    let fixture = test_dir().join(format!("pf-reactor-cancel-punt-{}.bin", std::process::id()));
    let payload: Vec<u8> = (0..64 * 1024u32).map(|index| (index % 251) as u8).collect();
    std::fs::write(&fixture, &payload).expect("write fixture");
    let probe_file = std::fs::File::open(&fixture).expect("open fixture");
    let storage =
        crate::disk::probe_storage(probe_file.as_fd(), probe_file.metadata().expect("meta").dev());
    drop(probe_file);
    if !storage.nowait {
        let _ = std::fs::remove_file(&fixture);
        return;
    }

    let pool = Pool::new(LARGE_READ);
    let mut reactor = OsReactor::on(Want::Uring).expect("uring");
    let mut seen = Vec::new();
    let handle = open_file(&mut reactor, &mut seen, 1, &fixture, OpenMode::Read);

    // Submit a large read, cancel it before completion (with cancel refused once to cover
    // CancelOwed), then immediately submit a replacement large read while the cancelled op is
    // still in flight.
    one(
        &mut reactor,
        10,
        Op::Read { handle, offset: 0, at: 0, len: LARGE_READ as u32 },
        Some(bare(&pool)),
    );
    assert_eq!(reactor.file_flying, 1);
    assert_eq!(reactor.file_active_ops, 1);

    reactor.faults.refuse_cancels = 1;
    let mut batch = vec![
        Submission {
            op: OpId(11),
            element: ElementId(1),
            kind: Op::Cancel { target: OpId(10) },
            buf: None,
            user: 11,
            fd: None,
        },
        Submission {
            op: OpId(12),
            element: ElementId(1),
            kind: Op::Read { handle, offset: LARGE_READ as u64, at: 0, len: LARGE_READ as u32 },
            buf: Some(bare(&pool)),
            user: 12,
            fd: None,
        },
    ];
    reactor.submit(&mut batch, &[]);
    assert_eq!(reactor.file_active_ops, 1, "only the replacement read should count as active");

    let cancelled = wait(&mut reactor, &mut seen, 10);
    assert_eq!(cancelled.result, IoResult::Cancelled);
    let replacement = wait(&mut reactor, &mut seen, 12);
    assert_eq!(replacement.result, IoResult::Ok(LARGE_READ));
    assert_eq!(
        replacement.buf.expect("replacement buf").memory.data(),
        &payload[LARGE_READ..LARGE_READ * 2]
    );
    assert_eq!(reactor.file_flying, 0);
    assert_eq!(reactor.file_active_ops, 0);

    let stats = reactor.punt_stats();
    assert_eq!(stats.punted_direct, 0, "cancelling op must not force parallel punt: {stats:?}");
    assert!(stats.nowait_hits >= 1, "replacement warm read should hit nowait: {stats:?}");
    let _ = std::fs::remove_file(&fixture);
}

#[cfg(target_os = "linux")]
#[test]
fn readiness_path_ops_preserve_submission_order() {
    let dir = test_dir();
    let src_path = dir.join(format!("pf-reactor-order-a-{}.bin", std::process::id()));
    let dst_path = dir.join(format!("pf-reactor-order-b-{}.bin", std::process::id()));
    std::fs::write(&src_path, b"ordered").expect("write");
    let _ = std::fs::remove_file(&dst_path);

    let mut reactor = OsReactor::on(Want::READINESS).expect("readiness");
    let mut seen = Vec::new();
    let mut next_op = 1u64;
    for round in 0..100usize {
        let (from_path, to_path) =
            if round % 2 == 0 { (&src_path, &dst_path) } else { (&dst_path, &src_path) };
        let from_bytes = from_path.as_os_str().as_encoded_bytes();
        let to_bytes = to_path.as_os_str().as_encoded_bytes();
        let mut names = Vec::with_capacity(from_bytes.len() + to_bytes.len());
        names.extend_from_slice(from_bytes);
        names.extend_from_slice(to_bytes);
        let from_name = Name { off: 0, len: from_bytes.len() as u32 };
        let to_name = Name { off: from_bytes.len() as u32, len: to_bytes.len() as u32 };
        let rename_op = next_op;
        let stat_op = next_op + 1;
        next_op += 2;
        let mut subs = vec![
            Submission {
                op: OpId(rename_op),
                element: ElementId(1),
                kind: Op::Rename { from: from_name, to: to_name },
                buf: None,
                user: rename_op,
                fd: None,
            },
            Submission {
                op: OpId(stat_op),
                element: ElementId(1),
                kind: Op::Stat { path: to_name },
                buf: None,
                user: stat_op,
                fd: None,
            },
        ];
        reactor.submit(&mut subs, &names);
        assert_eq!(wait(&mut reactor, &mut seen, rename_op).result, IoResult::Ok(0));
        assert_eq!(
            wait(&mut reactor, &mut seen, stat_op).result,
            IoResult::File { handle: Handle::NONE, len: 7, in_order: false },
            "round {round}: stat overtook rename"
        );
    }
    let _ = std::fs::remove_file(&src_path);
    let _ = std::fs::remove_file(&dst_path);
}

#[cfg(target_os = "linux")]
#[test]
fn readiness_file_reads_preserve_submission_order() {
    let fixture = test_dir().join(format!("pf-reactor-read-order-{}.bin", std::process::id()));
    let payload: Vec<u8> = (0..16 * 4096usize).map(|idx| (idx / 4096) as u8).collect();
    std::fs::write(&fixture, &payload).expect("write fixture");
    let pool = Pool::new(4096);
    for policy in [crate::Reads::InOrder, crate::Reads::Auto] {
        let mut reactor = OsReactor::on(Want::READINESS).expect("readiness");
        reactor.set_reads(policy);
        let mut seen = Vec::new();
        let handle = open_file(&mut reactor, &mut seen, 1, &fixture, OpenMode::ReadOnce);
        let mut subs = Vec::with_capacity(16);
        for chunk in 0..16u64 {
            subs.push(Submission {
                op: OpId(10 + chunk),
                element: ElementId(1),
                kind: Op::Read { handle, offset: chunk * 4096, at: 0, len: 4096 },
                buf: Some(bare(&pool)),
                user: chunk,
                fd: None,
            });
        }
        reactor.submit(&mut subs, &[]);
        let mut order = Vec::with_capacity(16);
        let started = Instant::now();
        let mut out = Vec::new();
        while order.len() < 16 {
            assert!(started.elapsed() < PATIENCE, "reads stalled");
            reactor.run_once(&mut out);
            for (_, comp) in out.drain(..) {
                assert_eq!(comp.result, IoResult::Ok(4096));
                let buf = comp.buf.expect("buf");
                assert_eq!(buf.memory.data()[0], comp.user as u8);
                order.push(comp.user);
            }
            if order.len() < 16 {
                reactor.park(Duration::from_millis(5));
            }
        }
        assert_eq!(order, (0..16u64).collect::<Vec<_>>(), "{policy:?}: reads reordered");
    }
    let _ = std::fs::remove_file(&fixture);
}

#[cfg(target_os = "linux")]
#[test]
fn four_cancelled_blocked_opens_do_not_starve_readiness_stat() {
    use std::sync::Arc;

    let dir = test_dir();
    let blocked_paths: Vec<std::path::PathBuf> = (1..=4u64)
        .map(|idx| dir.join(format!("pf-reactor-starve-{idx}-{}.bin", std::process::id())))
        .collect();
    let other_path = dir.join(format!("pf-reactor-starve-other-{}.bin", std::process::id()));
    for path in &blocked_paths {
        std::fs::write(path, b"slow").expect("write blocked fixture");
    }
    std::fs::write(&other_path, b"alive").expect("write other fixture");

    let mut reactor = OsReactor::on(Want::READINESS).expect("readiness");
    let gate = Arc::new(crate::file_pool::TestGate::new());
    reactor.file_pool.set_test_path_gate(Some(Arc::clone(&gate)));

    for (index, path) in blocked_paths.iter().enumerate() {
        let op_num = (index + 1) as u64;
        let bytes = path.as_os_str().as_encoded_bytes();
        let name = Name { off: 0, len: bytes.len() as u32 };
        let mut subs = vec![Submission {
            op: OpId(op_num),
            element: ElementId(1),
            kind: Op::Open { path: name, mode: OpenMode::Read },
            buf: None,
            user: op_num,
            fd: None,
        }];
        reactor.submit(&mut subs, bytes);
        assert!(
            gate.wait_until_blocked(index + 1, Duration::from_secs(2)),
            "open {op_num} did not reach worker"
        );
        one(&mut reactor, 100 + op_num, Op::Cancel { target: OpId(op_num) }, None);
    }

    // All four base workers are blocked in cancelled opens so an unrelated stat must still finish.
    let other_bytes = other_path.as_os_str().as_encoded_bytes();
    let other_name = Name { off: 0, len: other_bytes.len() as u32 };
    let mut stat_subs = vec![Submission {
        op: OpId(200),
        element: ElementId(1),
        kind: Op::Stat { path: other_name },
        buf: None,
        user: 200,
        fd: None,
    }];
    reactor.submit(&mut stat_subs, other_bytes);
    let mut seen = Vec::new();
    let stat_comp = wait(&mut reactor, &mut seen, 200);
    assert_eq!(stat_comp.result, IoResult::File { handle: Handle::NONE, len: 5, in_order: false });

    gate.release();
    for idx in 1..=4u64 {
        assert_eq!(wait(&mut reactor, &mut seen, idx).result, IoResult::Cancelled);
    }
    let retired_by = std::time::Instant::now() + Duration::from_secs(2);
    while reactor.file_pool.live_workers() > 4 && std::time::Instant::now() < retired_by {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(reactor.file_pool.live_workers(), 4, "idle rescue worker did not retire");
    for path in &blocked_paths {
        let _ = std::fs::remove_file(path);
    }
    let _ = std::fs::remove_file(&other_path);
}

#[cfg(target_os = "linux")]
#[test]
fn cancelled_running_create_still_orders_same_path_stat() {
    use std::sync::Arc;

    let target = test_dir().join(format!("pf-reactor-cancel-order-{}.bin", std::process::id()));
    let _ = std::fs::remove_file(&target);
    let bytes = target.as_os_str().as_encoded_bytes();
    let name = Name { off: 0, len: bytes.len() as u32 };

    let mut reactor = OsReactor::on(Want::READINESS).expect("readiness");
    let gate = Arc::new(crate::file_pool::TestGate::new());
    reactor.file_pool.set_test_path_gate(Some(Arc::clone(&gate)));

    let mut open_subs = vec![Submission {
        op: OpId(1),
        element: ElementId(1),
        kind: Op::Open { path: name, mode: OpenMode::Create },
        buf: None,
        user: 1,
        fd: None,
    }];
    reactor.submit(&mut open_subs, bytes);
    assert!(gate.wait_until_blocked(1, Duration::from_secs(2)));
    one(&mut reactor, 2, Op::Cancel { target: OpId(1) }, None);

    // Same-path Stat must wait until the cancelled Create finishes rather than overtaking it.
    let mut stat_subs = vec![Submission {
        op: OpId(3),
        element: ElementId(1),
        kind: Op::Stat { path: name },
        buf: None,
        user: 3,
        fd: None,
    }];
    reactor.submit(&mut stat_subs, bytes);
    let mut out = Vec::new();
    std::thread::sleep(Duration::from_millis(20));
    reactor.run_once(&mut out);
    assert!(
        out.is_empty(),
        "same-path stat overtook cancelled running create ({} done)",
        out.len()
    );

    gate.release();
    let mut seen = Vec::new();
    assert_eq!(wait(&mut reactor, &mut seen, 1).result, IoResult::Cancelled);
    assert_eq!(
        wait(&mut reactor, &mut seen, 3).result,
        IoResult::File { handle: Handle::NONE, len: 0, in_order: false }
    );
    let _ = std::fs::remove_file(&target);
}

#[cfg(target_os = "linux")]
#[test]
fn short_readiness_write_keeps_slot_lane_against_overlapping_write() {
    let fixture = test_dir().join(format!("pf-reactor-short-write-{}.bin", std::process::id()));
    let _ = std::fs::remove_file(&fixture);
    let pool = Pool::new(64);
    let mut reactor = OsReactor::on(Want::READINESS).expect("readiness");
    reactor.file_pool.set_test_max_write_chunk(Some(4));

    let mut seen = Vec::new();
    let handle = open_file(&mut reactor, &mut seen, 1, &fixture, OpenMode::Create);
    let mut first = bare(&pool);
    first.memory.as_mut_full()[..32].fill(b'A');
    first.memory.set_len(32);
    let mut second = bare(&pool);
    second.memory.as_mut_full()[..32].fill(b'B');
    second.memory.set_len(32);

    let mut subs = vec![
        Submission {
            op: OpId(2),
            element: ElementId(1),
            kind: Op::Write { handle, offset: 0 },
            buf: Some(first),
            user: 2,
            fd: None,
        },
        Submission {
            op: OpId(3),
            element: ElementId(1),
            kind: Op::Write { handle, offset: 0 },
            buf: Some(second),
            user: 3,
            fd: None,
        },
    ];
    reactor.submit(&mut subs, &[]);
    assert_eq!(wait(&mut reactor, &mut seen, 2).result, IoResult::Ok(32));
    assert_eq!(wait(&mut reactor, &mut seen, 3).result, IoResult::Ok(32));
    one(&mut reactor, 4, Op::Close { handle }, None);
    assert_eq!(wait(&mut reactor, &mut seen, 4).result, IoResult::Ok(0));
    assert_eq!(std::fs::read(&fixture).expect("read back"), vec![b'B'; 32]);
    let _ = std::fs::remove_file(&fixture);
}

#[cfg(target_os = "linux")]
fn filled(pool: &Pool, bytes: &[u8]) -> Buffer {
    let mut buf = bare(pool);
    buf.memory.as_mut_full()[..bytes.len()].copy_from_slice(bytes);
    buf.memory.set_len(bytes.len());
    buf
}

/// An empty write is a write of nothing, not a full disk, and the file keeps taking writes after.
#[cfg(target_os = "linux")]
#[test]
fn an_empty_write_completes_with_nothing_written() {
    for &want in BACKENDS {
        let fixture =
            test_dir().join(format!("pf-reactor-empty-write-{want:?}-{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&fixture);
        let pool = Pool::new(64);
        let mut reactor = OsReactor::on(want).expect("the backend");
        let mut seen = Vec::new();
        let handle = open_file(&mut reactor, &mut seen, 1, &fixture, OpenMode::Create);
        one(&mut reactor, 2, Op::Write { handle, offset: 0 }, Some(filled(&pool, b"abcd")));
        assert_eq!(wait(&mut reactor, &mut seen, 2).result, IoResult::Ok(4), "{want:?}");
        for (op_id, offset) in [(3, 2), (4, 4), (5, 64)] {
            one(&mut reactor, op_id, Op::Write { handle, offset }, Some(bare(&pool)));
            let done = wait(&mut reactor, &mut seen, op_id);
            assert_eq!(done.result, IoResult::Ok(0), "{want:?}: empty write at {offset}");
            let back = done.buf.expect("the empty buffer rides back");
            assert!(back.memory.data().is_empty(), "{want:?}");
        }
        assert_eq!(std::fs::read(&fixture).expect("read back"), b"abcd", "{want:?}");
        one(&mut reactor, 6, Op::Write { handle, offset: 4 }, Some(filled(&pool, b"ef")));
        assert_eq!(wait(&mut reactor, &mut seen, 6).result, IoResult::Ok(2), "{want:?}");
        one(&mut reactor, 7, Op::Close { handle }, None);
        assert_eq!(wait(&mut reactor, &mut seen, 7).result, IoResult::Ok(0), "{want:?}");
        assert_eq!(std::fs::read(&fixture).expect("read back"), b"abcdef", "{want:?}");
        let _ = std::fs::remove_file(&fixture);
    }
}

/// An enter the kernel turned away for now leaves the op waiting, started again on the next
/// pass. Only the ring enters on a push, readiness runs its file ops on the pool.
#[cfg(target_os = "linux")]
#[test]
fn a_push_refused_for_now_waits_and_is_started_again() {
    use rustix::io::Errno;

    let fixture = test_dir().join(format!("pf-reactor-refused-push-{}.bin", std::process::id()));
    let _ = std::fs::remove_file(&fixture);
    let pool = Pool::new(64);
    let mut reactor = OsReactor::on(Want::Uring).expect("uring");
    let mut seen = Vec::new();
    let handle = open_file(&mut reactor, &mut seen, 1, &fixture, OpenMode::Create);
    let started_again = |reactor: &mut OsReactor, seen: &mut Vec<Completion>, op_id: u64| {
        assert_eq!(reactor.faults.refuse_push, None, "op {op_id}: the refusal was met");
        let early = reactor.done.first().map(|(_, done)| done.result);
        assert_eq!(early, None, "op {op_id}: completed at the refusal");
        assert_eq!(reactor.waiting.len(), 1, "op {op_id}: waits to start again");
        assert!(!reactor.is_idle(), "op {op_id}: a waiting file op keeps teardown waiting");
        let mut out = Vec::new();
        reactor.run_once(&mut out);
        seen.extend(out.drain(..).map(|(_, done)| done));
        assert!(reactor.waiting.is_empty(), "op {op_id}: started on the next pass");
    };
    for (op_id, refusal, bytes) in
        [(2, Errno::BUSY, b"ab"), (3, Errno::AGAIN, b"cd"), (4, Errno::INTR, b"ef")]
    {
        reactor.faults.refuse_push = Some(refusal);
        let offset = (op_id - 2) * 2;
        one(&mut reactor, op_id, Op::Write { handle, offset }, Some(filled(&pool, bytes)));
        started_again(&mut reactor, &mut seen, op_id);
        assert_eq!(wait(&mut reactor, &mut seen, op_id).result, IoResult::Ok(2), "{refusal:?}");
    }
    let reader = open_file(&mut reactor, &mut seen, 8, &fixture, OpenMode::Read);
    reactor.faults.refuse_push = Some(Errno::BUSY);
    let whole = Op::Read { handle: reader, offset: 0, at: 0, len: 6 };
    one(&mut reactor, 5, whole, Some(bare(&pool)));
    started_again(&mut reactor, &mut seen, 5);
    let read = wait(&mut reactor, &mut seen, 5);
    assert_eq!(read.result, IoResult::Ok(6));
    assert_eq!(read.buf.expect("the read's buffer").memory.data(), b"abcdef");
    reactor.faults.refuse_push = Some(Errno::BADF);
    one(&mut reactor, 6, Op::Write { handle, offset: 6 }, Some(filled(&pool, b"gh")));
    let refused = wait(&mut reactor, &mut seen, 6);
    assert_eq!(refused.result, IoResult::Err(crate::errno(Errno::BADF)), "a lasting refusal");
    assert!(refused.buf.is_some(), "the refused write's buffer rides back");
    one(&mut reactor, 7, Op::Close { handle }, None);
    assert_eq!(wait(&mut reactor, &mut seen, 7).result, IoResult::Ok(0));
    assert_eq!(std::fs::read(&fixture).expect("read back"), b"abcdef");
    let _ = std::fs::remove_file(&fixture);
}

/// Submit `ops` in one batch, each with its buffer.
#[cfg(target_os = "linux")]
fn batch(reactor: &mut OsReactor, ops: Vec<(u64, Op, Buffer)>) {
    let mut subs: Vec<Submission> = ops
        .into_iter()
        .map(|(op_id, kind, buf)| Submission {
            op: OpId(op_id),
            element: ElementId(1),
            kind,
            buf: Some(buf),
            user: op_id,
            fd: None,
        })
        .collect();
    reactor.submit(&mut subs, &[]);
}

/// The next `count` completions, in the order they land.
#[cfg(target_os = "linux")]
fn arrivals(reactor: &mut OsReactor, count: usize) -> Vec<(u64, IoResult)> {
    let (start, mut out, mut landed) = (Instant::now(), Vec::new(), Vec::new());
    while landed.len() < count {
        assert!(start.elapsed() < PATIENCE, "only {landed:?} landed");
        reactor.run_once(&mut out);
        landed.extend(out.drain(..).map(|(_, done)| (done.op.0, done.result)));
        reactor.park(Duration::from_millis(5));
    }
    landed
}

/// Sends on a stream go out one at a time in the order submitted, a refused push among them.
/// The refusal shuts the pump, so the send behind it waits rather than going first.
#[cfg(target_os = "linux")]
#[test]
fn a_refused_send_keeps_its_place_ahead_of_the_next() {
    use std::io::Read;

    for &want in BACKENDS {
        let pool = Pool::new(64);
        let mut reactor = OsReactor::on(want).expect("the backend");
        let mut seen = Vec::new();
        let listener = std::net::TcpListener::bind(loopback()).expect("listen");
        let addr = listener.local_addr().expect("addr");
        one(&mut reactor, 1, Op::Connect { addr }, None);
        let IoResult::Socket { handle, .. } = wait(&mut reactor, &mut seen, 1).result else {
            panic!("{want:?}: connect failed");
        };
        let (mut peer, _) = listener.accept().expect("accept");
        reactor.faults.refuse_push = Some(rustix::io::Errno::AGAIN);
        batch(
            &mut reactor,
            vec![
                (2, Op::Send { handle, skip: 0 }, filled(&pool, b"first")),
                (3, Op::Send { handle, skip: 0 }, filled(&pool, b"second")),
            ],
        );
        let held = reactor.waiting.len();
        let landed = arrivals(&mut reactor, 2);
        let mut wire = [0u8; 11];
        peer.set_read_timeout(Some(PATIENCE)).expect("timeout");
        peer.read_exact(&mut wire).expect("both sends");
        assert_eq!(&wire, b"firstsecond", "{want:?}: landed {landed:?}");
        assert_eq!(held, 2, "{want:?}: the second send never reached the shut queue");
        assert_eq!(landed, [(2, IoResult::Ok(5)), (3, IoResult::Ok(6))], "{want:?}");
    }
}

/// Reads of an in-order file keep their order across a refused push.
#[cfg(target_os = "linux")]
#[test]
fn a_refused_in_order_read_keeps_its_place_ahead_of_the_next() {
    let fixture = test_dir().join(format!("pf-reactor-refused-order-{}.bin", std::process::id()));
    std::fs::write(&fixture, b"abcdefgh").expect("write fixture");
    let pool = Pool::new(64);
    let mut reactor = OsReactor::on(Want::Uring).expect("uring");
    reactor.set_reads(crate::Reads::InOrder);
    let mut seen = Vec::new();
    let opened = Name { off: 0, len: fixture.as_os_str().len() as u32 };
    let mut subs = vec![Submission {
        op: OpId(1),
        element: ElementId(1),
        kind: Op::Open { path: opened, mode: OpenMode::Read },
        buf: None,
        user: 1,
        fd: None,
    }];
    reactor.submit(&mut subs, fixture.as_os_str().as_encoded_bytes());
    let IoResult::File { handle, in_order: true, .. } = wait(&mut reactor, &mut seen, 1).result
    else {
        panic!("not an in-order file");
    };
    reactor.faults.refuse_push = Some(rustix::io::Errno::BUSY);
    batch(
        &mut reactor,
        vec![
            (2, Op::Read { handle, offset: 0, at: 0, len: 4 }, bare(&pool)),
            (3, Op::Read { handle, offset: 4, at: 0, len: 4 }, bare(&pool)),
        ],
    );
    let held = reactor.waiting.len();
    let landed = arrivals(&mut reactor, 2);
    assert_eq!(landed, [(2, IoResult::Ok(4)), (3, IoResult::Ok(4))]);
    assert_eq!(held, 2, "the second read never reached the shut queue");
    let _ = std::fs::remove_file(&fixture);
}

/// A read whose continuation off a short landing is refused goes out again ahead of the read
/// behind it on an in-order file, which waited on it.
#[cfg(target_os = "linux")]
#[test]
fn a_refused_continuation_keeps_its_place_ahead_of_the_next_read() {
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;

    let fixture = test_dir().join(format!("pf-reactor-refused-cont-{}.bin", std::process::id()));
    let payload: Vec<u8> = (0..16 * 1024u32).map(|index| (index % 223) as u8).collect();
    std::fs::write(&fixture, &payload).expect("write fixture");
    let probe_file = std::fs::File::open(&fixture).expect("open fixture");
    let storage =
        crate::disk::probe_storage(probe_file.as_fd(), probe_file.metadata().expect("meta").dev());
    drop(probe_file);
    if !storage.nowait {
        let _ = std::fs::remove_file(&fixture);
        return;
    }
    let pool = Pool::new(16 * 1024);
    let mut reactor = OsReactor::on(Want::Uring).expect("uring");
    reactor.set_reads(crate::Reads::InOrder);
    let mut seen = Vec::new();
    let handle = open_file(&mut reactor, &mut seen, 1, &fixture, OpenMode::Read);
    reactor.faults.short_nowait_bytes = Some(4096);
    batch(
        &mut reactor,
        vec![
            (2, Op::Read { handle, offset: 0, at: 0, len: 8192 }, bare(&pool)),
            (3, Op::Read { handle, offset: 8192, at: 0, len: 8192 }, bare(&pool)),
        ],
    );
    assert_eq!(reactor.waiting.len(), 1, "the second read waits on the first");
    reactor.faults.refuse_push = Some(rustix::io::Errno::BUSY);
    let (start, mut out, mut landed) = (Instant::now(), Vec::new(), Vec::new());
    while landed.len() < 2 {
        assert!(start.elapsed() < PATIENCE, "only {} landed", landed.len());
        reactor.run_once(&mut out);
        landed.extend(out.drain(..).map(|(_, done)| done));
        reactor.park(Duration::from_millis(5));
    }
    assert_eq!(reactor.faults.refuse_push, None, "the continuation was refused");
    assert!(reactor.punt_stats().nowait_partials >= 1, "the first read landed short");
    let order: Vec<(u64, IoResult)> = landed.iter().map(|done| (done.op.0, done.result)).collect();
    assert_eq!(order, [(2, IoResult::Ok(8192)), (3, IoResult::Ok(8192))]);
    for (done, from) in landed.iter().zip([0usize, 8192]) {
        let buf = done.buf.as_ref().expect("the read's buffer");
        assert_eq!(buf.memory.data(), &payload[from..from + 8192], "op {}", done.op.0);
    }
    let _ = std::fs::remove_file(&fixture);
}

/// A file op waiting to go out, its push refused or the table full, is not idle, so teardown
/// waits for it rather than dropping it.
#[cfg(target_os = "linux")]
#[test]
fn a_file_op_waiting_to_go_out_is_not_idle() {
    for &want in BACKENDS {
        let fixture =
            test_dir().join(format!("pf-reactor-waiting-idle-{want:?}-{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&fixture);
        let pool = Pool::new(64);
        let mut reactor = OsReactor::on(want).expect("the backend");
        let mut seen = Vec::new();
        let handle = open_file(&mut reactor, &mut seen, 1, &fixture, OpenMode::Create);
        let write = Submission {
            op: OpId(2),
            element: ElementId(1),
            kind: Op::Write { handle, offset: 0 },
            buf: Some(filled(&pool, b"kept")),
            user: 2,
            fd: None,
        };
        let idx = reactor.pend(write, handle).expect("a table entry");
        reactor.wait_at(idx, false);
        assert!(!reactor.is_idle(), "{want:?}: the write is owed");
        assert_eq!(wait(&mut reactor, &mut seen, 2).result, IoResult::Ok(4), "{want:?}");
        assert!(reactor.is_idle(), "{want:?}: and idle once it landed");
        assert_eq!(reactor.file_waiting, 0, "{want:?}");
        let _ = std::fs::remove_file(&fixture);
    }
}

/// An adopt whose submission carries no descriptor fails as EBADF, and the group goes on.
#[cfg(target_os = "linux")]
#[test]
fn an_adopt_carrying_no_descriptor_fails_as_a_bad_fd() {
    let fixture = test_dir().join(format!("pf-reactor-adopt-bad-{}.bin", std::process::id()));
    std::fs::write(&fixture, b"adopted").expect("write fixture");
    let bad_fd = IoResult::Err(crate::errno(rustix::io::Errno::BADF));
    let adopt = Op::Adopt { mode: OpenMode::Read };
    for &want in BACKENDS {
        let mut reactor = OsReactor::on(want).expect("the backend");
        let mut seen = Vec::new();
        for op_id in 1..=3 {
            one(&mut reactor, op_id, adopt, None);
            let result = wait(&mut reactor, &mut seen, op_id).result;
            assert_eq!(result, bad_fd, "{want:?}: adopt {op_id}");
        }
        let file = std::fs::File::open(&fixture).expect("open fixture");
        one_owning(&mut reactor, 4, adopt, None, Some(file.into()));
        let result = wait(&mut reactor, &mut seen, 4).result;
        assert!(matches!(result, IoResult::File { len: 7, .. }), "{want:?}: {result:?}");
    }
    let _ = std::fs::remove_file(&fixture);
}

/// Every writer of `reader`'s pipe is closed, the reactor's copy among them.
#[cfg(target_os = "linux")]
fn writers_gone(reader: &std::io::PipeReader) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let mut fds = [PollFd::new(reader, PollFlags::IN)];
    let polled = poll(&mut fds, Some(&Timespec { tv_sec: 0, tv_nsec: 0 }));
    polled.is_ok_and(|_| fds[0].revents().contains(PollFlags::HUP))
}

#[cfg(target_os = "linux")]
fn writers_go(reader: &std::io::PipeReader) -> bool {
    let start = Instant::now();
    while !writers_gone(reader) {
        if start.elapsed() > PATIENCE {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

/// Adopts a copy of `writer`, as `Io::adopt` submits one.
#[cfg(target_os = "linux")]
fn adopt_writer(r: &mut OsReactor, op: u64, writer: &std::io::PipeWriter, mode: OpenMode) {
    use std::os::fd::AsFd;
    let copy = writer.as_fd().try_clone_to_owned().expect("a copy of the writer");
    one_owning(r, op, Op::Adopt { mode }, None, Some(copy));
}

/// Blocks every base worker of the pool in an open, so a pool job submitted next stays queued.
/// Path jobs run one at a time, so each open but the last is cancelled to let the next one in,
/// and one stays uncancelled so no rescue worker is started. Opens 900 to 902 end cancelled.
#[cfg(target_os = "linux")]
fn stall_pool(
    reactor: &mut OsReactor,
    tag: &str,
) -> (std::sync::Arc<crate::file_pool::TestGate>, Vec<std::path::PathBuf>) {
    let gate = std::sync::Arc::new(crate::file_pool::TestGate::new());
    reactor.file_pool.set_test_path_gate(Some(std::sync::Arc::clone(&gate)));
    let paths: Vec<std::path::PathBuf> = (1..=4u64)
        .map(|n| test_dir().join(format!("pf-reactor-{tag}-{n}-{}.bin", std::process::id())))
        .collect();
    for (index, path) in paths.iter().enumerate() {
        std::fs::write(path, b"slow").expect("write fixture");
        let bytes = path.as_os_str().as_encoded_bytes();
        let name = Name { off: 0, len: bytes.len() as u32 };
        let op = 900 + index as u64;
        let kind = Op::Open { path: name, mode: OpenMode::Read };
        let mut subs = vec![Submission {
            op: OpId(op),
            element: ElementId(1),
            kind,
            buf: None,
            user: op,
            fd: None,
        }];
        reactor.submit(&mut subs, bytes);
        assert!(gate.wait_until_blocked(index + 1, PATIENCE), "open {op} reached no worker");
        if index < 3 {
            one(reactor, op + 50, Op::Cancel { target: OpId(op) }, None);
        }
    }
    (gate, paths)
}

/// The reactor's copy of an adopted descriptor lives until its handle is closed or the reactor
/// is dropped, and the adopter's own descriptor stays its own.
#[cfg(target_os = "linux")]
#[test]
fn an_adopted_descriptor_closes_with_its_handle_or_its_reactor() {
    for &want in BACKENDS {
        let mut reactor = OsReactor::on(want).expect("the backend");
        let mut seen = Vec::new();
        let (reader, writer) = std::io::pipe().expect("a pipe");
        adopt_writer(&mut reactor, 1, &writer, OpenMode::Read);
        let IoResult::File { handle, .. } = wait(&mut reactor, &mut seen, 1).result else {
            panic!("{want:?}: the adopt")
        };
        drop(writer);
        assert!(!writers_gone(&reader), "{want:?}: the reactor holds a copy");
        one(&mut reactor, 2, Op::Close { handle }, None);
        assert_eq!(wait(&mut reactor, &mut seen, 2).result, IoResult::Ok(0), "{want:?}");
        assert!(writers_go(&reader), "{want:?}: the close closed the copy");

        let (reader, writer) = std::io::pipe().expect("a pipe");
        adopt_writer(&mut reactor, 3, &writer, OpenMode::Read);
        assert!(matches!(wait(&mut reactor, &mut seen, 3).result, IoResult::File { .. }));
        drop(writer);
        assert!(!writers_gone(&reader), "{want:?}: the reactor holds a copy");
        drop(reactor);
        assert!(writers_go(&reader), "{want:?}: the reactor's drop closed the copy");
    }
}

/// A refused adopt closes its copy and leaves the adopter's descriptor as it was.
#[cfg(target_os = "linux")]
#[test]
fn a_refused_adopt_keeps_no_copy() {
    for &want in BACKENDS {
        let mut reactor = OsReactor::on(want).expect("the backend");
        let mut seen = Vec::new();
        let (reader, writer) = std::io::pipe().expect("a pipe");
        adopt_writer(&mut reactor, 1, &writer, OpenMode::Create);
        let refused = wait(&mut reactor, &mut seen, 1).result;
        assert_eq!(refused, IoResult::Err(IoError::Unsupported), "{want:?}");
        assert!(!writers_gone(&reader), "{want:?}: the adopter's writer is left open");
        drop(writer);
        assert!(writers_gone(&reader), "{want:?}: and the reactor holds no copy");
    }
}

/// An adopt that finds the op table full closes its copy as it fails. On the ring an adopt
/// completes in its submit and takes no table entry.
#[cfg(target_os = "linux")]
#[test]
fn an_adopt_into_a_full_op_table_closes_its_copy() {
    let mut reactor = OsReactor::on(Want::Epoll).expect("epoll");
    let mut seen = Vec::new();
    let filler = |op: u64| Submission {
        op: OpId(op),
        element: ElementId(1),
        kind: Op::Timer { after: Duration::ZERO },
        buf: None,
        user: op,
        fd: None,
    };
    let held: Vec<u32> = (1000..).map_while(|op| reactor.pend(filler(op), Handle::NONE)).collect();
    assert_eq!(held.len(), crate::MAX_PENDING, "the table is full");
    let (reader, writer) = std::io::pipe().expect("a pipe");
    adopt_writer(&mut reactor, 1, &writer, OpenMode::Read);
    assert_eq!(wait(&mut reactor, &mut seen, 1).result, IoResult::Err(IoError::Full));
    drop(writer);
    assert!(writers_gone(&reader), "the failed adopt closed its copy");
    for idx in held {
        reactor.finish(idx, IoResult::Cancelled);
    }
}

/// An adopt cancelled while its pool job waits for a worker closes its copy with the job.
#[cfg(target_os = "linux")]
#[test]
fn an_adopt_cancelled_before_it_ran_closes_its_copy() {
    let mut reactor = OsReactor::on(Want::Epoll).expect("epoll");
    let mut seen = Vec::new();
    let (gate, paths) = stall_pool(&mut reactor, "adopt-cancel");
    let (reader, writer) = std::io::pipe().expect("a pipe");
    adopt_writer(&mut reactor, 1, &writer, OpenMode::Read);
    one(&mut reactor, 2, Op::Cancel { target: OpId(1) }, None);
    assert_eq!(wait(&mut reactor, &mut seen, 1).result, IoResult::Cancelled);
    drop(writer);
    assert!(writers_gone(&reader), "the cancelled job closed its copy");
    gate.release();
    for op in 900..903 {
        assert_eq!(wait(&mut reactor, &mut seen, op).result, IoResult::Cancelled);
    }
    assert!(matches!(wait(&mut reactor, &mut seen, 903).result, IoResult::File { .. }));
    for path in &paths {
        let _ = std::fs::remove_file(path);
    }
}

/// A reactor dropped with an adopt still queued for a worker closes its copy, whether its pool
/// drains in time or gives up.
#[cfg(target_os = "linux")]
#[test]
fn a_reactor_dropped_with_an_adopt_queued_closes_its_copy() {
    for drain_fails in [false, true] {
        let mut reactor = OsReactor::on(Want::Epoll).expect("epoll");
        let (gate, paths) = stall_pool(&mut reactor, "adopt-drop");
        let (reader, writer) = std::io::pipe().expect("a pipe");
        adopt_writer(&mut reactor, 1, &writer, OpenMode::Read);
        reactor.faults.drain_fails = drain_fails;
        let releaser = {
            let gate = std::sync::Arc::clone(&gate);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                gate.release();
            })
        };
        drop(reactor);
        drop(writer);
        releaser.join().expect("the releaser");
        assert!(writers_go(&reader), "drain_fails {drain_fails}: the queued job closed its copy");
        for path in &paths {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(target_os = "linux")]
fn socket_links(r: &OsReactor, in_flight: bool) -> Vec<(i32, std::path::PathBuf)> {
    use std::os::fd::AsRawFd;
    r.slots
        .iter()
        .filter(|slot| (slot.flying > 0) == in_flight)
        .filter_map(|slot| slot.fd.as_ref().map(AsRawFd::as_raw_fd))
        .filter_map(|fd| {
            std::fs::read_link(format!("/proc/self/fd/{fd}")).ok().map(|link| (fd, link))
        })
        .collect()
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_ring_teardown_keeps_the_numbers_of_sockets_with_ops_in_flight_and_closes_the_rest() {
    let pool = Pool::new(2048);
    let mut r = OsReactor::on(Want::Uring).expect("the ring");
    let mut seen = Vec::new();
    let (busy, _) = bound(&mut r, &mut seen, 1);
    bound(&mut r, &mut seen, 2);
    one(&mut r, 3, Op::Recv { handle: busy }, Some(bare(&pool)));
    r.park(Duration::ZERO);
    let flying = socket_links(&r, true);
    let idle = socket_links(&r, false);
    assert_eq!((flying.len(), idle.len()), (1, 1), "one socket with a receive out, one idle");
    r.faults.drain_fails = true;
    drop(r);

    let now = |fd: i32| std::fs::read_link(format!("/proc/self/fd/{fd}")).ok();
    for (fd, link) in &flying {
        assert_eq!(now(*fd).as_ref(), Some(link), "a punted op may still look up number {fd}");
    }
    for (fd, link) in &idle {
        assert_ne!(now(*fd).as_ref(), Some(link), "the idle socket on {fd} closes");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn timed_out_path_worker_still_closes_unrelated_handles() {
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::Arc;

    let fixture = test_dir().join(format!("pf-reactor-drop-leak-{}.bin", std::process::id()));
    std::fs::write(&fixture, b"x").expect("write fixture");
    let bytes = fixture.as_os_str().as_encoded_bytes();
    let name = Name { off: 0, len: bytes.len() as u32 };

    let listener = TcpListener::bind(loopback()).expect("bind");
    let addr = listener.local_addr().expect("addr");
    let mut reactor = OsReactor::on(Want::READINESS).expect("readiness");
    let mut seen = Vec::new();
    one(&mut reactor, 1, Op::Connect { addr }, None);
    assert!(matches!(wait(&mut reactor, &mut seen, 1).result, IoResult::Socket { .. }));
    let (mut peer, _) = listener.accept().expect("accept");
    peer.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");

    // Stall one pathname open on the pool and force quiesce to time out immediately.
    let gate = Arc::new(crate::file_pool::TestGate::new());
    reactor.file_pool.set_test_path_gate(Some(Arc::clone(&gate)));
    let mut subs = vec![Submission {
        op: OpId(2),
        element: ElementId(1),
        kind: Op::Open { path: name, mode: OpenMode::Read },
        buf: None,
        user: 2,
        fd: None,
    }];
    reactor.submit(&mut subs, bytes);
    assert!(gate.wait_until_blocked(1, Duration::from_secs(2)));
    reactor.faults.drain_fails = true;
    drop(reactor);

    // Even while the path worker is still blocked, the unrelated TCP socket must be closed.
    let mut buf = [0u8; 1];
    assert_eq!(peer.read(&mut buf).expect("peer sees EOF"), 0);
    gate.release();
    let _ = std::fs::remove_file(&fixture);
}

#[cfg(target_os = "linux")]
#[test]
fn a_reactor_of_files_on_epoll_parks_for_duration_max_until_its_pool_op_lands() {
    use std::sync::Arc;

    let fixture = test_dir().join(format!("pf-reactor-park-max-{}.bin", std::process::id()));
    std::fs::write(&fixture, b"max").expect("write fixture");
    let bytes = fixture.as_os_str().as_encoded_bytes();
    let name = Name { off: 0, len: bytes.len() as u32 };

    let mut reactor = OsReactor::files(Want::Epoll, 32).expect("epoll");
    let gate = Arc::new(crate::file_pool::TestGate::new());
    reactor.file_pool.set_test_path_gate(Some(Arc::clone(&gate)));
    let mut subs = vec![Submission {
        op: OpId(1),
        element: ElementId(1),
        kind: Op::Open { path: name, mode: OpenMode::Read },
        buf: None,
        user: 1,
        fd: None,
    }];
    reactor.submit(&mut subs, bytes);
    assert!(gate.wait_until_blocked(1, Duration::from_secs(2)));
    let opener = {
        let gate = Arc::clone(&gate);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            gate.release();
        })
    };
    assert!(reactor.park(Duration::MAX), "the landed open ends the park");
    opener.join().expect("the opener");
    let mut seen = Vec::new();
    assert!(matches!(wait(&mut reactor, &mut seen, 1).result, IoResult::File { len: 3, .. }));
    let _ = std::fs::remove_file(&fixture);
}

#[test]
fn android_dns_validator_rejects_nxdomain_and_nodata() {
    let mut packet = [0u8; 32];
    // DNS header with ANCOUNT = 1.
    packet[6..8].copy_from_slice(&1u16.to_be_bytes());
    assert_eq!(crate::sys::validate_dns_answer(0, 24, &packet), Ok(24));
    // Clamped to buffer length when wire response exceeded buffer.
    assert_eq!(crate::sys::validate_dns_answer(0, 64, &packet), Ok(32));
    // NXDOMAIN (rcode = 3) with a positive wire response must map to NoRecord.
    assert_eq!(
        crate::sys::validate_dns_answer(3, 24, &packet),
        Err(crate::sys::QueryError::NoRecord)
    );
    // SERVFAIL (rcode = 2) must map to NoRecord.
    assert_eq!(
        crate::sys::validate_dns_answer(2, 24, &packet),
        Err(crate::sys::QueryError::NoRecord)
    );
    // NOERROR with ANCOUNT = 0 (NODATA) must map to NoRecord.
    packet[6..8].copy_from_slice(&0u16.to_be_bytes());
    assert_eq!(
        crate::sys::validate_dns_answer(0, 24, &packet),
        Err(crate::sys::QueryError::NoRecord)
    );
    // Truncated header or negative return must map to NoRecord.
    packet[6..8].copy_from_slice(&1u16.to_be_bytes());
    assert_eq!(
        crate::sys::validate_dns_answer(0, 8, &packet),
        Err(crate::sys::QueryError::NoRecord)
    );
    assert_eq!(
        crate::sys::validate_dns_answer(0, -1, &packet),
        Err(crate::sys::QueryError::NoRecord)
    );
}
