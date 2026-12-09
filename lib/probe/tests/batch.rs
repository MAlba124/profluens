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

use profluens_core::fetch::{FileError, drive_file, drive_slice};
use profluens_core::id::ElementId;
use profluens_core::io::{Completion, Handle, IoError, IoResult, Op, Reactor, Submission};
use profluens_probe::{BatchError, Caps, OpenAt, OpenBatch, Opened, Want};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Every committed media fixture, a source file no container leads and a missing path.
fn inputs() -> Vec<PathBuf> {
    let dirs = [
        "lib/probe/tests/fixtures",
        "plugins/containers/tests/fixtures/mp4",
        "plugins/containers/tests/fixtures/mkv",
        "plugins/containers/tests/fixtures/avi",
        "plugins/containers/tests/fixtures/ogg",
        "plugins/containers/tests/fixtures/flv",
        "plugins/containers/tests/fixtures/mpegts",
        "plugins/containers/tests/fixtures/tsdemux",
        "plugins/containers/tests/fixtures/ps",
        "fixtures/out",
    ];
    let mut paths = Vec::new();
    for dir in dirs {
        let dir_path = root().join(dir);
        let read_dir = match std::fs::read_dir(&dir_path) {
            Ok(entries) => entries,
            Err(err) if std::env::var_os("CI").is_some() => {
                panic!(
                    "CI is set but fixture directory {} is missing ({err}); run cargo xtask fixtures",
                    dir_path.display()
                );
            }
            Err(_) => continue,
        };
        let mut added = 0usize;
        for entry in read_dir.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_file()) {
                paths.push(entry.path());
                added += 1;
            }
        }
        if dir == "fixtures/out" && std::env::var_os("CI").is_some() {
            assert!(added > 0, "CI is set but fixtures/out has no generated fixtures");
        }
    }
    paths.sort();
    assert!(paths.len() >= 20, "{} fixtures", paths.len());
    paths.push(root().join("lib/probe/src/batch.rs"));
    paths.push(root().join("lib/probe/tests/no such file.mkv"));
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
        opened.meta().parts(),
        opened.skipped,
        opened.index().parts()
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
        for backend in [profluens_reactor::Want::Uring, profluens_reactor::Want::READINESS] {
            let Ok(mut reactor) = profluens_reactor::OsReactor::files(backend, 256) else {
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

/// More reads than a batch of every fixture makes, many times over.
const MAX_READS: usize = 1 << 20;

/// Files in memory, each read cut to `chunk` bytes and every turn's completions handed back
/// last first, so short reads and reordering are both exercised. `lag` empty turns go by before
/// each delivery, a busy seeking disk.
struct Scrambled {
    files: Vec<(Vec<u8>, Vec<u8>)>,
    /// The length each file's open reports, its own unless a test states another.
    told: Vec<u64>,
    /// Reads answered, past [`MAX_READS`] a file is read forever.
    reads: usize,
    chunk: usize,
    lag: u32,
    waited: u32,
    done: Vec<(ElementId, Completion)>,
    opens: usize,
    closes: usize,
}

impl Scrambled {
    fn new(files: Vec<(Vec<u8>, Vec<u8>)>, chunk: usize, lag: u32) -> Scrambled {
        let told = files.iter().map(|(_, bytes)| bytes.len() as u64).collect();
        Scrambled {
            files,
            told,
            reads: 0,
            chunk,
            lag,
            waited: 0,
            done: Vec::new(),
            opens: 0,
            closes: 0,
        }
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
                            len: self.told[index],
                            in_order: false,
                        },
                        None => IoResult::Err(IoError::NotFound),
                    }
                }
                Op::Read { handle, offset, at, len } => {
                    self.reads += 1;
                    assert!(self.reads <= MAX_READS, "a file read forever");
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
                Op::Cancel { .. } => continue,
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

/// Files cut short of the length their opens report, as files truncated after their stat, end
/// as opens told their real length do, one refused and one opened, within the patience. The
/// other files open as alone.
#[test]
fn files_shorter_than_their_stated_length_end_and_the_rest_open() {
    let paths = inputs();
    let mut expect = sequential(&paths, Want::ALL, Caps::default());
    let mut reactor = Scrambled::new(in_memory(&paths), 1000, 0);
    // a transport stream whose streams' heads are cut off, a Matroska file cut inside its head
    let cuts = [
        ("plugins/containers/tests/fixtures/mpegts/h264_aac.ts", 6000),
        ("fixtures/out/chapters.mkv", 100),
    ];
    let mut alone = Vec::new();
    for (name, cut) in cuts {
        let path = root().join(name);
        let input = paths.iter().position(|p| *p == path).unwrap();
        let file = reactor.files.iter().position(|f| f.0 == path.as_os_str().as_encoded_bytes());
        let bytes = &mut reactor.files[file.unwrap()].1;
        assert!(bytes.len() > 4 * cut, "{name}");
        bytes.truncate(cut);
        let mut machine = OpenAt::new(cut as u64, Want::ALL, Caps::default());
        expect[input] = match drive_slice(&mut machine, bytes) {
            Ok(opened) => seen(&opened),
            Err(error) => Seen::Refused(error.to_string()),
        };
        alone.push(input);
    }
    assert!(matches!(expect[alone[0]], Seen::Opened(_)), "{:?}", expect[alone[0]]);
    assert!(matches!(expect[alone[1]], Seen::Refused(_)), "{:?}", expect[alone[1]]);
    let mut batch = OpenBatch::new(7, Want::ALL, Caps::default());
    batch.set_patience(Duration::from_millis(200));
    let mut got: Vec<Option<Seen>> = (0..paths.len()).map(|_| None).collect();
    batch.run(&mut reactor, &paths, |input, result, _| {
        let seen = match result {
            Ok(opened) => seen(&opened),
            Err(BatchError::Fetch(error)) => Seen::Refused(error.to_string()),
            Err(BatchError::Open(IoError::NotFound)) => Seen::Missing,
            Err(error) => panic!("{}: {error}", paths[input].display()),
        };
        assert!(got[input].replace(seen).is_none(), "{} emitted twice", paths[input].display());
    });
    let got: Vec<Seen> = got.into_iter().map(|seen| seen.expect("every path emitted")).collect();
    assert_same(&paths, &expect, &got, "cut short of the stated length");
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
    batch.set_patience(Duration::from_millis(30));
    let mut emitted = vec![0; paths.len()];
    batch.run(&mut reactor, &paths, |input, result, _| {
        assert_eq!(result.unwrap_err(), BatchError::Stalled);
        emitted[input] += 1;
    });
    assert_eq!(emitted, vec![1; paths.len()]);
}

/// An open that times out is cancelled, and if it still races and succeeds during cleanup its
/// handle is closed rather than leaked.
#[test]
fn late_open_during_drain_cancels_and_closes_handle() {
    struct LateOpen {
        pending_open: Option<(ElementId, profluens_core::io::OpId, u64)>,
        cancels: usize,
        closes: Vec<Handle>,
        ready: Vec<(ElementId, Completion)>,
    }

    impl Reactor for LateOpen {
        fn submit(&mut self, subs: &mut Vec<Submission>, _names: &[u8]) {
            for sub in subs.drain(..) {
                match sub.kind {
                    Op::Open { .. } => {
                        self.pending_open = Some((sub.element, sub.op, sub.user));
                    }
                    Op::Cancel { .. } => {
                        self.cancels += 1;
                        if let Some((element, op, user)) = self.pending_open.take() {
                            self.ready.push((
                                element,
                                Completion {
                                    op,
                                    user,
                                    result: IoResult::File {
                                        handle: Handle::new(7, 1),
                                        len: 128,
                                        in_order: false,
                                    },
                                    buf: None,
                                },
                            ));
                        }
                    }
                    Op::Close { handle } => {
                        self.closes.push(handle);
                        self.ready.push((
                            sub.element,
                            Completion {
                                op: sub.op,
                                user: sub.user,
                                result: IoResult::Ok(0),
                                buf: None,
                            },
                        ));
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
        }

        fn run_once(&mut self, out: &mut Vec<(ElementId, Completion)>) {
            out.clear();
            out.append(&mut self.ready);
        }

        fn due_in(&self) -> Option<Duration> {
            None
        }

        fn is_idle(&self) -> bool {
            self.pending_open.is_none() && self.ready.is_empty()
        }

        fn park(&mut self, timeout: Duration) -> bool {
            std::thread::sleep(timeout.min(Duration::from_millis(5)));
            false
        }
    }

    let mut reactor =
        LateOpen { pending_open: None, cancels: 0, closes: Vec::new(), ready: Vec::new() };
    let mut batch = OpenBatch::new(1, Want::TRACKS, Caps::default());
    batch.set_patience(Duration::from_millis(15));
    let paths = [PathBuf::from("/slow/video.mkv")];
    let mut errors = Vec::new();
    batch.run(&mut reactor, &paths, |_, result, _| {
        errors.push(result.unwrap_err());
    });
    assert_eq!(errors, vec![BatchError::Stalled]);
    assert_eq!(reactor.cancels, 1);
    assert_eq!(reactor.closes, vec![Handle::new(7, 1)]);
}

/// An empty batch does not touch the reactor, and foreign completions are never closed.
#[test]
fn unrelated_completions_are_not_consumed_by_empty_batch_or_closed() {
    struct Foreign {
        ready: Vec<(ElementId, Completion)>,
        closes: Vec<Handle>,
        run_once_calls: usize,
    }

    impl Reactor for Foreign {
        fn submit(&mut self, subs: &mut Vec<Submission>, _names: &[u8]) {
            for sub in subs.drain(..) {
                match sub.kind {
                    Op::Open { .. } => {
                        // Inject a foreign file completion on the same slot index first.
                        self.ready.push((
                            sub.element,
                            Completion {
                                op: profluens_core::io::OpId(999_999),
                                user: 0,
                                result: IoResult::File {
                                    handle: Handle::new(42, 3),
                                    len: 64,
                                    in_order: false,
                                },
                                buf: None,
                            },
                        ));
                        self.ready.push((
                            sub.element,
                            Completion {
                                op: sub.op,
                                user: sub.user,
                                result: IoResult::Err(IoError::NotFound),
                                buf: None,
                            },
                        ));
                    }
                    Op::Close { handle } => self.closes.push(handle),
                    _ => {}
                }
            }
        }

        fn run_once(&mut self, out: &mut Vec<(ElementId, Completion)>) {
            self.run_once_calls += 1;
            out.clear();
            out.append(&mut self.ready);
        }

        fn due_in(&self) -> Option<Duration> {
            None
        }

        fn is_idle(&self) -> bool {
            self.ready.is_empty()
        }
    }

    let foreign = (
        ElementId(99),
        Completion {
            op: profluens_core::io::OpId(123),
            user: 77,
            result: IoResult::Ok(1),
            buf: None,
        },
    );
    let mut reactor = Foreign { ready: vec![foreign], closes: Vec::new(), run_once_calls: 0 };
    let mut batch = OpenBatch::new(2, Want::TRACKS, Caps::default());
    batch.run(&mut reactor, &[] as &[PathBuf], |_, _, _| panic!("empty batch emitted"));
    assert_eq!(reactor.run_once_calls, 0);
    assert_eq!(reactor.ready.len(), 1, "empty batch must not drain unrelated completions");

    reactor.ready.clear();
    let paths = [PathBuf::from("/missing.mkv")];
    batch.run(&mut reactor, &paths, |_, result, _| {
        assert_eq!(result.unwrap_err(), BatchError::Open(IoError::NotFound));
    });
    assert!(reactor.closes.is_empty(), "foreign handle must never be closed");
}

/// Spurious wakes from `park` and unrelated completions do not extend patience indefinitely.
#[test]
fn periodic_park_wakes_do_not_extend_patience_indefinitely() {
    struct Noisy {
        turns: usize,
        wakes: usize,
    }

    impl Reactor for Noisy {
        fn submit(&mut self, subs: &mut Vec<Submission>, _names: &[u8]) {
            subs.clear();
        }

        fn run_once(&mut self, out: &mut Vec<(ElementId, Completion)>) {
            self.turns += 1;
            out.clear();
            out.push((
                ElementId(77),
                Completion {
                    op: profluens_core::io::OpId(self.turns as u64),
                    user: 0,
                    result: IoResult::Ok(0),
                    buf: None,
                },
            ));
        }

        fn due_in(&self) -> Option<Duration> {
            None
        }

        fn is_idle(&self) -> bool {
            false
        }

        fn park(&mut self, timeout: Duration) -> bool {
            self.wakes += 1;
            std::thread::sleep(timeout.min(Duration::from_millis(2)));
            true
        }
    }

    let mut reactor = Noisy { turns: 0, wakes: 0 };
    let mut batch = OpenBatch::new(1, Want::TRACKS, Caps::default());
    batch.set_patience(Duration::from_millis(20));
    let started = std::time::Instant::now();
    let paths = [PathBuf::from("/stuck.mkv")];
    let mut stalled = 0usize;
    batch.run(&mut reactor, &paths, |_, result, _| {
        assert_eq!(result.unwrap_err(), BatchError::Stalled);
        stalled += 1;
    });
    assert_eq!(stalled, 1);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "patience dragged out: {:?}",
        started.elapsed()
    );
    assert!(reactor.turns < 500, "too many progress-free turns: {}", reactor.turns);
}

/// A close refused with `IoError::Full` is retried until accepted, and a post-deadline late open
/// can be explicitly reclaimed via `OpenBatch::drain`.
#[test]
fn refused_close_retries_and_lingering_open_drains() {
    struct FlakyClose {
        refuse_closes: usize,
        close_attempts: usize,
        closed: Vec<Handle>,
        ready: Vec<(ElementId, Completion)>,
    }

    impl Reactor for FlakyClose {
        fn submit(&mut self, subs: &mut Vec<Submission>, _names: &[u8]) {
            for sub in subs.drain(..) {
                let result = match sub.kind {
                    Op::Open { .. } => {
                        IoResult::File { handle: Handle::new(3, 1), len: 0, in_order: false }
                    }
                    Op::Close { handle } => {
                        self.close_attempts += 1;
                        if self.refuse_closes > 0 {
                            self.refuse_closes -= 1;
                            IoResult::Err(IoError::Full)
                        } else {
                            self.closed.push(handle);
                            IoResult::Ok(0)
                        }
                    }
                    Op::Cancel { .. } => continue,
                    other => panic!("unexpected {other:?}"),
                };
                self.ready.push((
                    sub.element,
                    Completion { op: sub.op, user: sub.user, result, buf: sub.buf },
                ));
            }
        }

        fn run_once(&mut self, out: &mut Vec<(ElementId, Completion)>) {
            out.clear();
            out.append(&mut self.ready);
        }

        fn due_in(&self) -> Option<Duration> {
            None
        }

        fn is_idle(&self) -> bool {
            self.ready.is_empty()
        }
    }

    let mut reactor =
        FlakyClose { refuse_closes: 2, close_attempts: 0, closed: Vec::new(), ready: Vec::new() };
    let mut batch = OpenBatch::new(1, Want::TRACKS, Caps::default());
    batch.set_patience(Duration::from_millis(50));
    let paths = [PathBuf::from("/empty.bin")];
    batch.run(&mut reactor, &paths, |_, _, _| {});
    assert_eq!(reactor.close_attempts, 3, "retried Full closes until accepted");
    assert_eq!(reactor.closed, vec![Handle::new(3, 1)]);
    assert_eq!(batch.lingering(), 0);

    // Permanently Full reactor stops at patience and exposes lingering cleanup via `drain`.
    let mut stuck = FlakyClose {
        refuse_closes: usize::MAX,
        close_attempts: 0,
        closed: Vec::new(),
        ready: Vec::new(),
    };
    let mut batch = OpenBatch::new(1, Want::TRACKS, Caps::default());
    batch.set_patience(Duration::from_millis(15));
    batch.run(&mut stuck, &paths, |_, _, _| {});
    assert!(batch.lingering() > 0);
    stuck.refuse_closes = 0;
    assert!(batch.drain(&mut stuck));
    assert_eq!(stuck.closed, vec![Handle::new(3, 1)]);
    assert_eq!(batch.lingering(), 0);
}

/// An idle reactor may still hold an open waiting on an outside event. Cleanup must keep tracking
/// it so `lingering()` stays nonzero and a later `drain` closes the handle once it arrives.
#[test]
fn idle_reactor_late_open_stays_lingering_until_reclaimed() {
    struct IdleLate {
        pending: Option<(ElementId, profluens_core::io::OpId, u64)>,
        ready: Vec<(ElementId, Completion)>,
        closed: Vec<Handle>,
    }

    impl Reactor for IdleLate {
        fn submit(&mut self, subs: &mut Vec<Submission>, _names: &[u8]) {
            for sub in subs.drain(..) {
                match sub.kind {
                    Op::Open { .. } => self.pending = Some((sub.element, sub.op, sub.user)),
                    Op::Close { handle } => {
                        self.closed.push(handle);
                        self.ready.push((
                            sub.element,
                            Completion {
                                op: sub.op,
                                user: sub.user,
                                result: IoResult::Ok(0),
                                buf: None,
                            },
                        ));
                    }
                    Op::Cancel { .. } => {}
                    other => panic!("unexpected {other:?}"),
                }
            }
        }

        fn run_once(&mut self, out: &mut Vec<(ElementId, Completion)>) {
            out.clear();
            out.append(&mut self.ready);
        }

        fn due_in(&self) -> Option<Duration> {
            None
        }

        fn is_idle(&self) -> bool {
            self.ready.is_empty()
        }
    }

    let mut reactor = IdleLate { pending: None, ready: Vec::new(), closed: Vec::new() };
    let mut batch = OpenBatch::new(1, Want::TRACKS, Caps::default());
    batch.set_patience(Duration::from_millis(20));
    let paths = [PathBuf::from("/outside/event.mkv")];
    batch.run(&mut reactor, &paths, |_, result, _| {
        assert_eq!(result.unwrap_err(), BatchError::Stalled);
    });
    assert_eq!(batch.lingering(), 1, "unsettled open must remain tracked after idle turns");
    assert!(!batch.drain(&mut reactor), "drain must not claim success while open is unsettled");

    // Outside event later delivers the late open completion so drain reclaims and closes it.
    let (element, op, user) = reactor.pending.take().unwrap();
    reactor.ready.push((
        element,
        Completion {
            op,
            user,
            result: IoResult::File { handle: Handle::new(9, 2), len: 64, in_order: false },
            buf: None,
        },
    ));
    assert!(batch.drain(&mut reactor));
    assert_eq!(batch.lingering(), 0);
    assert_eq!(reactor.closed, vec![Handle::new(9, 2)]);
}
