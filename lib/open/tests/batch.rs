// Test fixtures allocate and read the disk freely.
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use pf_open::{BatchError, Caps, OpenAt, OpenBatch, Opened, Want};
use profluens_core::fetch::{FileError, drive_file};
use profluens_core::id::ElementId;
use profluens_core::io::{Completion, Handle, IoError, IoResult, Op, Reactor, Submission};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Every committed media fixture, a source file no container leads and a missing path.
fn inputs() -> Vec<PathBuf> {
    let dirs = [
        "lib/open/tests/fixtures",
        "plugins/formats/mp4/tests/fixtures",
        "plugins/formats/mkv/tests/fixtures",
        "plugins/formats/avi/tests/fixtures",
        "plugins/formats/ogg/tests/fixtures",
        "plugins/formats/flv/tests/fixtures",
        "plugins/formats/ts/tests/fixtures",
        "plugins/formats/tsdemux/tests/fixtures",
        "plugins/formats/ps/tests/fixtures",
        "fixtures/out",
    ];
    let mut paths = Vec::new();
    for dir in dirs {
        let Ok(read_dir) = std::fs::read_dir(root().join(dir)) else { continue };
        for entry in read_dir.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_file()) {
                paths.push(entry.path());
            }
        }
    }
    paths.sort();
    assert!(paths.len() >= 20, "{} fixtures", paths.len());
    paths.push(root().join("lib/open/src/batch.rs"));
    paths.push(root().join("lib/open/tests/no such file.mkv"));
    paths
}

/// What a test compares of one open, the index by its debug form.
#[derive(Debug, PartialEq)]
enum Seen {
    Opened(String),
    Refused(String),
    Missing,
}

fn seen(opened: &Opened) -> Seen {
    Seen::Opened(format!(
        "{:?} {} {} {:?} {:?} {:?} {:?} {:?} {:?}",
        opened.kind,
        opened.len,
        opened.duration_ns,
        &opened.head[..],
        opened.tracks,
        opened.arena,
        opened.meta,
        opened.skipped,
        opened.index
    ))
}

/// Each path opened alone with blocking reads.
fn sequential(paths: &[PathBuf], want: Want, caps: Caps) -> Vec<Seen> {
    paths
        .iter()
        .map(|path| {
            let Ok(file) = std::fs::File::open(path) else { return Seen::Missing };
            let len = file.metadata().unwrap().len();
            match drive_file(&mut OpenAt::new(len, want, caps), &file) {
                Ok(opened) => seen(&opened),
                Err(FileError::Fetch(error)) => Seen::Refused(error.to_string()),
                Err(error) => panic!("{}: {error}", path.display()),
            }
        })
        .collect()
}

fn batched(
    reactor: &mut dyn Reactor,
    paths: &[PathBuf],
    depth: usize,
    want: Want,
    caps: Caps,
) -> Vec<Seen> {
    let mut out: Vec<Option<Seen>> = (0..paths.len()).map(|_| None).collect();
    let mut batch = OpenBatch::new(depth, want, caps);
    batch.run(reactor, paths, |input, result, reads| {
        let got = match result {
            Ok(opened) => {
                assert!(reads.needs >= 1, "{}", paths[input].display());
                seen(&opened)
            }
            Err(BatchError::Fetch(error)) => Seen::Refused(error.to_string()),
            Err(BatchError::Open(IoError::NotFound)) => Seen::Missing,
            Err(error) => panic!("{}: {error}", paths[input].display()),
        };
        assert!(out[input].replace(got).is_none(), "{} emitted twice", paths[input].display());
    });
    out.into_iter().map(|got| got.expect("every path emitted")).collect()
}

fn assert_same(paths: &[PathBuf], want: &[Seen], got: &[Seen], what: &str) {
    for ((path, want), got) in paths.iter().zip(want).zip(got) {
        assert_eq!(got, want, "{what}: {}", path.display());
    }
}

/// The ring and epoll at every depth, the default window and one small enough that heads take
/// several reads, open each file as a lone blocking open does.
#[test]
fn a_batch_opens_each_file_as_a_lone_open_does() {
    let paths = inputs();
    let small = Caps { window: 4 << 10, ..Caps::default() };
    for (want, caps) in
        [(Want::TRACKS, Caps::default()), (Want::ALL, Caps::default()), (Want::ALL, small)]
    {
        let expect = sequential(&paths, want, caps);
        assert!(expect.iter().filter(|seen| matches!(seen, Seen::Opened(_))).count() >= 20);
        for backend in [pf_reactor::Want::Uring, pf_reactor::Want::READINESS] {
            let Ok(mut reactor) = pf_reactor::OsReactor::files(backend, 256) else {
                eprintln!("no {backend:?} reactor, skipped");
                continue;
            };
            let mut batch_runs = 0;
            for depth in [1, 3, 64] {
                let got = batched(&mut reactor, &paths, depth, want, caps);
                assert_same(&paths, &expect, &got, &format!("{backend:?} depth {depth} {want:?}"));
                batch_runs += 1;
            }
            assert_eq!(batch_runs, 3);
        }
    }
}

/// Files in memory, each read cut to `chunk` bytes and every turn's completions handed back
/// last first, so short reads and reordering are both exercised. `lag` empty turns go by before
/// each delivery, a busy seeking disk.
struct Scrambled {
    files: Vec<(Vec<u8>, Vec<u8>)>,
    chunk: usize,
    lag: u32,
    waited: u32,
    done: Vec<(ElementId, Completion)>,
    opens: usize,
    closes: usize,
}

impl Scrambled {
    fn new(files: Vec<(Vec<u8>, Vec<u8>)>, chunk: usize, lag: u32) -> Scrambled {
        Scrambled { files, chunk, lag, waited: 0, done: Vec::new(), opens: 0, closes: 0 }
    }
}

impl Reactor for Scrambled {
    fn submit(&mut self, subs: &mut Vec<Submission>, names: &[u8]) {
        for sub in subs.drain(..) {
            let mut buf = sub.buf;
            let result = match sub.kind {
                Op::Open { path, .. } => {
                    self.opens += 1;
                    match self.files.iter().position(|(name, _)| name == path.of(names)) {
                        Some(index) => IoResult::File {
                            handle: Handle::new(index as u32, 0),
                            len: self.files[index].1.len() as u64,
                            in_order: false,
                        },
                        None => IoResult::Err(IoError::NotFound),
                    }
                }
                Op::Read { handle, offset, at, len } => {
                    let bytes = &self.files[handle.slot() as usize].1;
                    let memory = &mut buf.as_mut().unwrap().memory;
                    let from = (offset as usize).min(bytes.len());
                    let room = memory.capacity() - at as usize;
                    let count = (len as usize).min(room).min(self.chunk).min(bytes.len() - from);
                    let at = at as usize;
                    memory.as_mut_full()[at..at + count]
                        .copy_from_slice(&bytes[from..from + count]);
                    memory.set_len(at + count);
                    IoResult::Ok(count)
                }
                Op::Close { .. } => {
                    self.closes += 1;
                    IoResult::Ok(0)
                }
                other => panic!("unexpected {other:?}"),
            };
            self.done.push((sub.element, Completion { op: sub.op, user: sub.user, result, buf }));
        }
    }

    fn run_once(&mut self, out: &mut Vec<(ElementId, Completion)>) {
        out.clear();
        if self.waited < self.lag {
            self.waited += 1;
            return;
        }
        self.waited = 0;
        out.extend(self.done.drain(..).rev());
    }

    fn due_in(&self) -> Option<Duration> {
        None
    }

    fn is_idle(&self) -> bool {
        self.done.is_empty()
    }
}

fn in_memory(paths: &[PathBuf]) -> Vec<(Vec<u8>, Vec<u8>)> {
    paths
        .iter()
        .filter_map(|path| {
            let bytes = std::fs::read(path).ok()?;
            Some((path.as_os_str().as_encoded_bytes().to_vec(), bytes))
        })
        .collect()
}

#[test]
fn short_reads_and_reordered_completions_open_the_same() {
    let paths = inputs();
    let expect = sequential(&paths, Want::ALL, Caps::default());
    let files = in_memory(&paths);
    for chunk in [1000, 4096, 1 << 20] {
        let mut reactor = Scrambled::new(files.clone(), chunk, 0);
        let got = batched(&mut reactor, &paths, 7, Want::ALL, Caps::default());
        assert_same(&paths, &expect, &got, &format!("chunk {chunk}"));
        assert_eq!(reactor.opens, paths.len());
        assert_eq!(
            reactor.closes,
            paths.len() - 1,
            "every opened file closed, the missing one not"
        );
    }
}

/// A reactor that never completes fails every file in flight as stalled, and each is emitted once.
#[test]
fn a_reactor_that_never_answers_stalls_every_file() {
    struct Silent;
    impl Reactor for Silent {
        fn submit(&mut self, subs: &mut Vec<Submission>, _names: &[u8]) {
            subs.clear();
        }
        fn run_once(&mut self, out: &mut Vec<(ElementId, Completion)>) {
            out.clear();
        }
        fn due_in(&self) -> Option<Duration> {
            None
        }
        fn is_idle(&self) -> bool {
            true
        }
    }
    let paths: Vec<PathBuf> = (0..5).map(|n| PathBuf::from(format!("/nowhere/{n}.mkv"))).collect();
    let mut emitted = vec![0; paths.len()];
    OpenBatch::new(2, Want::TRACKS, Caps::default()).run(
        &mut Silent,
        &paths,
        |input, result, _| {
            assert_eq!(result.unwrap_err(), BatchError::Stalled);
            emitted[input] += 1;
        },
    );
    assert_eq!(emitted, vec![1; paths.len()]);
}

/// Ops in flight that answer late, many quiet waits apart but within the patience, are no stall.
#[test]
fn a_slow_busy_reactor_is_no_stall() {
    let paths = inputs();
    let expect = sequential(&paths, Want::TRACKS, Caps::default());
    // a quiet wait counts half a second, 20 of them are 10 s of a 30 s patience
    let mut reactor = Scrambled::new(in_memory(&paths), 1 << 20, 20);
    let got = batched(&mut reactor, &paths, 16, Want::TRACKS, Caps::default());
    assert_same(&paths, &expect, &got, "lag 20");
}

/// Ops in flight that never answer fail their files once the patience runs out.
#[test]
fn ops_that_never_answer_fail_after_the_patience() {
    let paths = inputs();
    let mut reactor = Scrambled::new(in_memory(&paths), 1 << 20, u32::MAX);
    let mut batch = OpenBatch::new(4, Want::TRACKS, Caps::default());
    batch.set_patience(Duration::from_secs(3));
    let mut emitted = vec![0; paths.len()];
    batch.run(&mut reactor, &paths, |input, result, _| {
        assert_eq!(result.unwrap_err(), BatchError::Stalled);
        emitted[input] += 1;
    });
    assert_eq!(emitted, vec![1; paths.len()]);
}
