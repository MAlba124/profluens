#![cfg(target_os = "linux")]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines
)]

use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::time::{Duration, Instant};

use profluens_core::buffer::{Buffer, BufferFlags};
use profluens_core::id::{ElementId, FormatId};
use profluens_core::io::{Completion, Handle, IoResult, Op, OpId, OpenMode, Reactor, Submission};
use profluens_core::memory::{Memory, Pool};
use profluens_core::time::Timestamp;
use profluens_reactor::{OsReactor, Want};

const FILE_BYTES: usize = 8 << 20;
const SLOT: usize = 64 << 10;
const SENTINEL: u8 = 0xEE;

fn pattern(offset: usize) -> u8 {
    (offset.wrapping_mul(31) ^ (offset >> 9)) as u8
}

fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn make_file(name: &str) -> (std::path::PathBuf, File) {
    let dir = std::env::temp_dir().join(format!("pf-stress-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("data.bin");
    let bytes: Vec<u8> = (0..FILE_BYTES).map(pattern).collect();
    File::create(&path).unwrap().write_all(&bytes).unwrap();
    let file = File::open(&path).unwrap();
    (path, file)
}

fn buffer(memory: Memory) -> Buffer {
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

struct Pending {
    offset: u64,
    at: u32,
    shared: Option<(Memory, Vec<u8>)>,
}

struct Rig {
    reactor: OsReactor,
    next: u64,
    pending: HashMap<u64, Pending>,
    parked: Vec<Memory>,
    done: Vec<Completion>,
    checked: u64,
    cancelled: u64,
}

impl Rig {
    fn submit(&mut self, kind: Op, buf: Option<Buffer>) -> OpId {
        self.submit_owning(kind, buf, None)
    }

    fn submit_owning(&mut self, kind: Op, buf: Option<Buffer>, fd: Option<OwnedFd>) -> OpId {
        let op = OpId(self.next);
        self.next += 1;
        let mut subs = vec![Submission { op, element: ElementId(1), kind, buf, user: op.0, fd }];
        self.reactor.submit(&mut subs, &[]);
        op
    }

    fn turn(&mut self) {
        let mut out = Vec::new();
        self.reactor.run_once(&mut out);
        for (_, completion) in out {
            self.done.push(completion);
        }
    }

    fn wait(&mut self, op: OpId) -> Completion {
        let start = Instant::now();
        loop {
            if let Some(i) = self.done.iter().position(|c| c.op == op) {
                return self.done.remove(i);
            }
            assert!(start.elapsed() < Duration::from_secs(20), "{op:?} never completed");
            self.turn();
            self.reactor.park(Duration::from_millis(2));
        }
    }

    fn adopt(&mut self, file: &File) -> Handle {
        let copy = file.as_fd().try_clone_to_owned().expect("a copy of the file");
        let op = self.submit_owning(Op::Adopt { mode: OpenMode::Read }, None, Some(copy));
        match self.wait(op).result {
            IoResult::File { handle, .. } => handle,
            other => panic!("adopt gave {other:?}"),
        }
    }

    fn settle(&mut self) {
        let mut done = std::mem::take(&mut self.done);
        for completion in done.drain(..) {
            self.check(completion);
        }
    }

    fn check(&mut self, completion: Completion) {
        let Some(pending) = self.pending.remove(&completion.op.0) else {
            assert!(completion.buf.is_none(), "an unread completion carried a buffer");
            return;
        };
        if let Some((memory, copy)) = pending.shared.as_ref() {
            assert_eq!(memory.data(), &copy[..], "the kernel wrote a slot another view shares");
        }
        let Some(mut buf) = completion.buf else {
            panic!("a read came back without its buffer");
        };
        match completion.result {
            IoResult::Ok(n) => {
                let data = buf.memory.data();
                let start = pending.at as usize;
                assert_eq!(data.len(), start + n, "length of the filled window");
                for (index, byte) in data[start..].iter().enumerate() {
                    let at = pending.offset as usize + index;
                    assert_eq!(*byte, pattern(at), "byte {at} wrong");
                }
                self.checked += 1;
            }
            IoResult::Cancelled => self.cancelled += 1,
            IoResult::Err(_) => {}
            other => panic!("a read gave {other:?}"),
        }
        let full = buf.memory.as_mut_full();
        full.fill(SENTINEL);
        let len = full.len();
        buf.memory.set_len(len);
        self.parked.push(buf.memory);
        if self.parked.len() > 48 {
            let memory = self.parked.remove(0);
            assert!(
                memory.data().iter().all(|b| *b == SENTINEL),
                "a returned buffer was written after its completion"
            );
        }
    }
}

fn churn(want: Want, name: &str, seed: u64) {
    let (_path, file) = make_file(name);
    let pool = Pool::bounded(SLOT, 512);
    let mut state = seed;
    for round in 0..40 {
        let mut rig = Rig {
            reactor: OsReactor::on(want).expect("backend"),
            next: 1,
            pending: HashMap::new(),
            parked: Vec::new(),
            done: Vec::new(),
            checked: 0,
            cancelled: 0,
        };
        let mut handle = rig.adopt(&file);
        let mut issued: Vec<OpId> = Vec::new();
        for step in 0..300 {
            let pick = xorshift(&mut state);
            let offset = (xorshift(&mut state) as usize % (FILE_BYTES - SLOT)) as u64;
            let at = (pick % 3) as u32 * 512;
            let mut memory = pool.acquire();
            memory.as_mut_full().fill(0x11);
            let shared = pick.is_multiple_of(9).then(|| {
                let copy = memory.as_mut_full().to_vec();
                let len = copy.len();
                memory.set_len(len);
                (memory.clone(), memory.data().to_vec())
            });
            let len = (pick >> 16) as u32 % (SLOT as u32 - at) + 1;
            let op = rig.submit(Op::Read { handle, offset, at, len }, Some(buffer(memory)));
            rig.pending.insert(op.0, Pending { offset, at, shared });
            issued.push(op);
            match pick % 13 {
                0 | 1 => {
                    let target = issued[(xorshift(&mut state) as usize) % issued.len()];
                    rig.submit(Op::Cancel { target }, None);
                }
                2 if step % 4 == 0 => {
                    rig.submit(Op::Close { handle }, None);
                    handle = rig.adopt(&file);
                }
                _ => {}
            }
            if pick.is_multiple_of(3) {
                rig.turn();
                rig.settle();
            }
        }
        if round % 4 == 3 {
            drop(rig.reactor);
            for (_, pending) in rig.pending.drain() {
                if let Some((memory, copy)) = pending.shared {
                    assert_eq!(
                        memory.data(),
                        &copy[..],
                        "a shared slot written by a dropped reactor"
                    );
                }
            }
            continue;
        }
        let start = Instant::now();
        while !rig.pending.is_empty() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{} reads never completed",
                rig.pending.len()
            );
            rig.turn();
            rig.settle();
            rig.reactor.park(Duration::from_millis(2));
        }
        for memory in rig.parked.drain(..) {
            assert!(
                memory.data().iter().all(|b| *b == SENTINEL),
                "a returned buffer was written after its completion"
            );
        }
        eprintln!("{name} round {round}: checked {} cancelled {}", rig.checked, rig.cancelled);
    }
}

#[test]
fn reads_across_cancel_close_and_drop_on_the_ring() {
    churn(Want::Uring, "uring", 0x2545_f491_4f6c_dd1d);
}

#[test]
fn reads_across_cancel_close_and_drop_on_epoll_and_its_file_pool() {
    churn(Want::Epoll, "epoll", 0x9e37_79b9_7f4a_7c15);
}
