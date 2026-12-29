//! An MP4 head for describing tracks, read without its sample tables. The walk hops from box
//! header to box header, copies what a track description is made of and leaves the tables
//! behind each `stsd` on the disk, megabytes of a movie's `moov`.

// App-side setup before any pipeline, one head buffer per open.
#![allow(clippy::disallowed_methods)]

use std::convert::Infallible;

use profluens_core::fetch::{Fetch, Need, Step};

use super::head::MAX_MOOV;

/// Each read past what is held, enough for a track's boxes up to its `stsd` and first `stts` runs.
pub const CHUNK: usize = 16 << 10;
/// A box outside `stbl` past this is left out, cover art in a `udta`.
const LEAF_MAX: u64 = 64 << 10;
const STSD_MAX: u64 = 1 << 20;
/// Runs of an `stts` kept, a constant frame rate is one or two.
const STTS_RUNS: usize = 512;
const FTYP_MAX: u64 = 4 << 10;
const MAX_STEPS: u32 = 1 << 14;

const STTS: u8 = 1;
const STSC: u8 = 2;
const STSZ: u8 = 4;
const STCO: u8 = 8;

/// What [`Mp4SparseAt`] ends in.
#[derive(Debug, PartialEq, Eq)]
pub enum Sparse {
    /// The `ftyp` and a `moov` rebuilt of the boxes read. Each `stbl` not held whole keeps its
    /// `stsd`, the first runs of its `stts` and empty tables in place of the others, so a
    /// track's bitrate from its sample sizes and the delay of audio without priming behind an
    /// edit are unknown, and its frame duration is that of the first runs. Byte offsets in it
    /// are not the file's.
    Head(Vec<u8>),
    /// The file needs its whole head, a fragmented or compressed movie or a layout the walk does
    /// not take.
    Whole,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Level {
    Top,
    Moov,
    Trak,
    Mdia,
    Minf,
    Stbl,
}

impl Level {
    /// The level a child box of this one opens, None for a box copied or left out.
    fn child(self, kind: [u8; 4]) -> Option<Level> {
        match (self, &kind) {
            (Level::Top, b"moov") => Some(Level::Moov),
            (Level::Moov, b"trak") => Some(Level::Trak),
            (Level::Trak, b"mdia") => Some(Level::Mdia),
            (Level::Mdia, b"minf") => Some(Level::Minf),
            (Level::Minf, b"stbl") => Some(Level::Stbl),
            _ => None,
        }
    }
}

/// A container the walk is inside, where it ends in the file and where its header sits in the
/// head being built.
#[derive(Clone, Copy, Debug)]
struct Open {
    level: Level,
    end: u64,
    out_at: usize,
}

#[derive(Clone, Copy, Debug)]
struct Header {
    kind: [u8; 4],
    /// 8, or 16 with a largesize.
    header: u64,
    size: u64,
}

/// The header of the box `bytes` start, in a container with `room` bytes left, ISO/IEC 14496-12
/// section 4.2. None for one cut short, smaller than its header or past its container.
fn header(bytes: &[u8], room: u64) -> Option<Header> {
    let &[a, b, c, d, k0, k1, k2, k3] = bytes.get(..8)? else { return None };
    let (header, size) = match u32::from_be_bytes([a, b, c, d]) {
        0 => (8, room),
        1 => {
            let &[a, b, c, d, e, f, g, h] = bytes.get(8..16)? else { return None };
            (16, u64::from_be_bytes([a, b, c, d, e, f, g, h]))
        }
        size => (8, u64::from(size)),
    };
    (size >= header && size <= room).then_some(Header { kind: [k0, k1, k2, k3], header, size })
}

/// The held bytes from `at` on, to the end of the window or of the chunk, whichever holds more.
/// A box across the window's end is read into the chunk from its first byte.
fn held_from<'a>(window: &'a [u8], chunk: &'a [u8], chunk_at: u64, at: u64) -> &'a [u8] {
    let in_window = usize::try_from(at).ok().and_then(|at| window.get(at..)).unwrap_or(&[]);
    let in_chunk = match at.checked_sub(chunk_at) {
        Some(skip) if skip < chunk.len() as u64 => &chunk[skip as usize..],
        _ => &[],
    };
    if in_chunk.len() > in_window.len() { in_chunk } else { in_window }
}

/// `[at, end)` where the window or the chunk holds all of it.
fn held<'a>(
    window: &'a [u8],
    chunk: &'a [u8],
    chunk_at: u64,
    at: u64,
    end: u64,
) -> Option<&'a [u8]> {
    let from = held_from(window, chunk, chunk_at, at);
    from.get(..usize::try_from(end.checked_sub(at)?).ok()?)
}

fn be32(bytes: &[u8], at: usize) -> u32 {
    bytes.get(at..at + 4).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// A box of `kind` with `body` appended to `out`.
fn put(out: &mut Vec<u8>, kind: [u8; 4], body: &[&[u8]]) {
    let size = 8 + body.iter().map(|part| part.len()).sum::<usize>();
    out.extend_from_slice(&(size as u32).to_be_bytes());
    out.extend_from_slice(&kind);
    for part in body {
        out.extend_from_slice(part);
    }
}

enum Walk {
    More,
    Read { at: u64, end: u64 },
    Head,
    Whole,
}

/// Walks a file of `len` bytes for the head [`Sparse::Head`] describes, `window` its first
/// bytes. Reads [`CHUNK`] at each box header it does not hold, and a box it copies whole.
#[derive(Debug)]
pub struct Mp4SparseAt {
    len: u64,
    window: Vec<u8>,
    /// The last read.
    chunk: Vec<u8>,
    chunk_at: u64,
    /// Where the read in flight has to reach.
    asked: Option<u64>,
    /// The last read asked, asked again it would bring nothing new.
    last: Option<(u64, u64)>,
    got: usize,
    out: Vec<u8>,
    /// The next box header in the file.
    at: u64,
    stack: [Open; 6],
    depth: usize,
    steps: u32,
    /// The open `stbl` gave its `stsd`.
    stsd: bool,
    /// The tables the open `stbl` gave, [`STTS`] and on.
    seen: u8,
}

impl Mp4SparseAt {
    pub fn new(window: Vec<u8>, len: u64) -> Mp4SparseAt {
        let top = Open { level: Level::Top, end: len, out_at: 0 };
        Mp4SparseAt {
            len,
            window,
            chunk: Vec::new(),
            chunk_at: 0,
            asked: None,
            last: None,
            got: 0,
            out: Vec::new(),
            at: 0,
            stack: [top; 6],
            depth: 0,
            steps: 0,
            stsd: false,
            seen: 0,
        }
    }

    /// The window back, for the next read into it.
    pub fn into_window(self) -> Vec<u8> {
        self.window
    }

    fn ask(&mut self, at: u64, end: u64) -> Need {
        let want = (end - at).max(CHUNK as u64).min(self.len - at) as usize;
        self.chunk.clear();
        self.chunk.resize(want, 0);
        (self.chunk_at, self.asked) = (at, Some(end));
        Need { at, len: want }
    }

    fn step(&mut self) -> Walk {
        let open = self.stack[self.depth];
        if self.at.saturating_add(8) > open.end {
            if open.level == Level::Top {
                return Walk::Whole;
            }
            let Ok(size) = u32::try_from(self.out.len() - open.out_at) else { return Walk::Whole };
            self.out[open.out_at..open.out_at + 4].copy_from_slice(&size.to_be_bytes());
            (self.at, self.depth) = (open.end, self.depth - 1);
            return if open.level == Level::Moov { Walk::Head } else { Walk::More };
        }
        let room = open.end - self.at;
        let hdr_end = self.at + room.min(16);
        let (window, chunk, chunk_at) = (&self.window[..], &self.chunk[..], self.chunk_at);
        let Some(bytes) = held(window, chunk, chunk_at, self.at, hdr_end) else {
            if open.level == Level::Stbl && self.stsd {
                // the tables behind the stsd are not read, the ones a track needs stand in
                self.stub_rest();
                self.at = open.end;
                return Walk::More;
            }
            return Walk::Read { at: self.at, end: hdr_end };
        };
        let Some(hdr) = header(bytes, room) else { return Walk::Whole };
        let end = self.at + hdr.size;
        let whole = held(window, chunk, chunk_at, self.at, end);
        match (open.level, &hdr.kind, whole) {
            (Level::Top, b"ftyp", Some(bytes)) if self.at == 0 && hdr.size <= FTYP_MAX => {
                self.out.extend_from_slice(bytes);
            }
            (Level::Top, b"ftyp", None) if self.at == 0 && hdr.size <= FTYP_MAX => {
                return Walk::Read { at: self.at, end };
            }
            (Level::Top, b"moov", _) if hdr.size > MAX_MOOV => return Walk::Whole,
            (Level::Top, b"moof" | b"sidx", _) | (Level::Moov, b"mvex" | b"cmov", _) => {
                return Walk::Whole;
            }
            (Level::Top, kind, _) if kind != b"moov" => {}
            (Level::Stbl, kind, Some(bytes)) => {
                self.out.extend_from_slice(bytes);
                match kind {
                    b"stsd" => self.stsd = true,
                    b"stts" => self.seen |= STTS,
                    b"stsc" => self.seen |= STSC,
                    b"stsz" | b"stz2" => self.seen |= STSZ,
                    b"stco" | b"co64" => self.seen |= STCO,
                    _ => {}
                }
            }
            (Level::Stbl, b"stsd", None) if hdr.size > STSD_MAX => return Walk::Whole,
            (Level::Stbl, b"stsd", None) => return Walk::Read { at: self.at, end },
            (Level::Stbl, kind, None) => {
                let body = held_from(window, chunk, chunk_at, self.at + hdr.header);
                self.seen |= cut_table(&mut self.out, *kind, body);
            }
            (level, _, Some(bytes)) if level != Level::Top => self.out.extend_from_slice(bytes),
            (level, kind, _) => match level.child(*kind) {
                Some(child) => {
                    self.depth += 1;
                    self.stack[self.depth] = Open { level: child, end, out_at: self.out.len() };
                    self.out.extend_from_slice(&[0; 4]);
                    self.out.extend_from_slice(kind);
                    if child == Level::Stbl {
                        (self.stsd, self.seen) = (false, 0);
                    }
                    self.at += hdr.header;
                    return Walk::More;
                }
                None if hdr.size <= LEAF_MAX => return Walk::Read { at: self.at, end },
                None => {}
            },
        }
        self.at = end;
        Walk::More
    }

    /// Empty tables for the ones a track needs that the walk did not reach.
    fn stub_rest(&mut self) {
        for (bit, kind, body) in [
            (STTS, *b"stts", &[0u8; 8][..]),
            (STSC, *b"stsc", &[0u8; 8][..]),
            (STSZ, *b"stsz", &[0u8; 12][..]),
            (STCO, *b"stco", &[0u8; 8][..]),
        ] {
            if self.seen & bit == 0 {
                put(&mut self.out, kind, &[body]);
            }
        }
        self.seen = STTS | STSC | STSZ | STCO;
    }
}

/// A table not held whole, written as the part a description reads. `body` is what is held of
/// it. The bit of the table written, 0 for one left out.
fn cut_table(out: &mut Vec<u8>, kind: [u8; 4], body: &[u8]) -> u8 {
    match &kind {
        b"stts" if body.len() >= 8 => {
            let runs = ((body.len() - 8) / 8).min(be32(body, 4) as usize).min(STTS_RUNS);
            put(out, kind, &[&body[..4], &(runs as u32).to_be_bytes(), &body[8..8 + 8 * runs]]);
            STTS
        }
        b"stsz" | b"stz2" if body.len() >= 12 => {
            put(out, kind, &[&body[..8], &[0; 4]]);
            STSZ
        }
        b"stsc" => {
            put(out, kind, &[&[0; 8]]);
            STSC
        }
        b"stco" | b"co64" => {
            put(out, *b"stco", &[&[0; 8]]);
            STCO
        }
        _ => 0,
    }
}

impl Fetch for Mp4SparseAt {
    type Out = Sparse;
    type Err = Infallible;

    fn poll(&mut self) -> Result<Step<Sparse>, Infallible> {
        if let Some(end) = self.asked.take() {
            self.chunk.truncate(self.got);
            if self.chunk_at + (self.chunk.len() as u64) < end {
                return Ok(Step::Done(Sparse::Whole));
            }
        }
        loop {
            self.steps += 1;
            if self.steps > MAX_STEPS {
                return Ok(Step::Done(Sparse::Whole));
            }
            match self.step() {
                Walk::More => {}
                Walk::Read { at, end } if self.last == Some((at, end)) => {
                    return Ok(Step::Done(Sparse::Whole));
                }
                Walk::Read { at, end } => {
                    self.last = Some((at, end));
                    return Ok(Step::Need(self.ask(at, end)));
                }
                Walk::Head => return Ok(Step::Done(Sparse::Head(std::mem::take(&mut self.out)))),
                Walk::Whole => return Ok(Step::Done(Sparse::Whole)),
            }
        }
    }

    fn buf(&mut self) -> &mut [u8] {
        &mut self.chunk
    }

    fn filled(&mut self, n: usize) {
        self.got = n.min(self.chunk.len());
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use profluens_core::fetch::drive_slice_log;

    use super::*;

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((8 + body.len()) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    /// A leaf of `len` body bytes, each byte told by the kind and its place.
    fn leaf(kind: &[u8; 4], len: usize) -> Vec<u8> {
        let body: Vec<u8> = (0..len).map(|at| kind[at % 4] ^ (at as u8)).collect();
        boxed(kind, &body)
    }

    /// A table of `count` entries of `width` bytes behind its version, flags and count.
    fn table(kind: &[u8; 4], count: u32, width: usize) -> Vec<u8> {
        let mut body = vec![0u8; 4];
        body.extend_from_slice(&count.to_be_bytes());
        body.extend((0..count as usize * width).map(|at| (at % 251) as u8 + 1));
        boxed(kind, &body)
    }

    fn stsz(constant: u32, count: u32) -> Vec<u8> {
        let mut body = vec![0u8; 4];
        body.extend_from_slice(&constant.to_be_bytes());
        body.extend_from_slice(&count.to_be_bytes());
        if constant == 0 {
            body.extend((0..count as usize * 4).map(|at| (at % 249) as u8 + 1));
        }
        boxed(b"stsz", &body)
    }

    struct TrakSpec {
        samples: u32,
        runs: u32,
        constant: u32,
        stsd_last: bool,
        name: bool,
    }

    const MOVIE: TrakSpec =
        TrakSpec { samples: 100_000, runs: 1, constant: 0, stsd_last: false, name: false };

    fn trak(spec: &TrakSpec) -> Vec<u8> {
        let stsd = leaf(b"stsd", 300);
        let mut tables = table(b"stts", spec.runs, 8);
        tables.extend(table(b"ctts", spec.samples, 8));
        tables.extend(table(b"stss", spec.samples / 50, 4));
        tables.extend(table(b"stsc", 3, 12));
        tables.extend(stsz(spec.constant, spec.samples));
        tables.extend(table(b"stco", spec.samples / 10, 4));
        let stbl = match spec.stsd_last {
            true => [tables, stsd].concat(),
            false => [stsd, tables].concat(),
        };
        let minf = [leaf(b"vmhd", 12), leaf(b"dinf", 28), boxed(b"stbl", &stbl)].concat();
        let mdia = [leaf(b"mdhd", 24), leaf(b"hdlr", 37), boxed(b"minf", &minf)].concat();
        let mut body = [leaf(b"tkhd", 84), leaf(b"edts", 28), boxed(b"mdia", &mdia)].concat();
        if spec.name {
            body.extend(boxed(b"udta", &leaf(b"name", 9)));
        }
        boxed(b"trak", &body)
    }

    fn moov(traks: &[TrakSpec], behind: &[Vec<u8>]) -> Vec<u8> {
        let mut body = leaf(b"mvhd", 100);
        traks.iter().for_each(|spec| body.extend(trak(spec)));
        behind.iter().for_each(|child| body.extend_from_slice(child));
        boxed(b"moov", &body)
    }

    fn ftyp() -> Vec<u8> {
        boxed(b"ftyp", b"isom\0\0\x02\0isomiso2mp41")
    }

    fn faststart(traks: &[TrakSpec], behind: &[Vec<u8>]) -> Vec<u8> {
        [ftyp(), moov(traks, behind), leaf(b"mdat", 300_000)].concat()
    }

    fn run(file: &[u8], window: usize) -> (Sparse, Vec<Need>) {
        let mut log = Vec::new();
        let window = file[..window.min(file.len())].to_vec();
        let mut machine = Mp4SparseAt::new(window, file.len() as u64);
        let out = drive_slice_log(&mut machine, file, &mut log).unwrap();
        for need in &log {
            assert!(need.len > 0 && need.at + need.len as u64 <= file.len() as u64, "{need:?}");
        }
        (out, log)
    }

    fn head(file: &[u8], window: usize) -> (Vec<u8>, Vec<Need>) {
        match run(file, window) {
            (Sparse::Head(head), log) => (head, log),
            (Sparse::Whole, log) => panic!("no sparse head, reads {log:?}"),
        }
    }

    /// The children of the box body `body`, each with its kind and whole bytes, the sizes
    /// filling the body exactly.
    fn children(body: &[u8]) -> Vec<([u8; 4], &[u8])> {
        let (mut at, mut out) = (0, Vec::new());
        while at < body.len() {
            let hdr = header(&body[at..], (body.len() - at) as u64).unwrap();
            out.push((hdr.kind, &body[at..at + hdr.size as usize]));
            at += hdr.size as usize;
        }
        assert_eq!(at, body.len());
        out
    }

    /// The body of the first box of each kind in `path`, one inside the other.
    fn inside<'a>(mut bytes: &'a [u8], path: &[&[u8; 4]], nth_trak: usize) -> &'a [u8] {
        for kind in path {
            let nth = if *kind == b"trak" { nth_trak } else { 0 };
            let found = children(bytes).into_iter().filter(|(k, _)| k == *kind).nth(nth);
            bytes = &found.unwrap_or_else(|| panic!("no {:?}", std::str::from_utf8(*kind))).1[8..];
        }
        bytes
    }

    const STBL: [&[u8; 4]; 5] = [b"moov", b"trak", b"mdia", b"minf", b"stbl"];

    fn kinds(body: &[u8]) -> Vec<String> {
        children(body).iter().map(|(k, _)| String::from_utf8_lossy(k).into_owned()).collect()
    }

    #[test]
    fn the_tables_behind_each_stsd_stay_on_the_disk() {
        let file = faststart(&[MOVIE, MOVIE], &[boxed(b"udta", &leaf(b"meta", 90))]);
        assert!(file.len() > 2 << 20, "megabytes of tables");
        let (head, log) = head(&file, CHUNK);
        // the second trak and the udta behind it, one read each
        assert_eq!(log.len(), 2, "{log:?}");
        assert!(log.iter().all(|need| need.len <= CHUNK), "{log:?}");
        assert!(head.len() < 4096, "{} bytes", head.len());
        assert_eq!(kinds(&head), ["ftyp", "moov"]);
        assert_eq!(kinds(inside(&head, &[b"moov"], 0)), ["mvhd", "trak", "trak", "udta"]);
        for nth in 0..2 {
            let stbl = inside(&head, &STBL, nth);
            assert_eq!(kinds(stbl), ["stsd", "stts", "stsc", "stsz", "stco"]);
            assert_eq!(children(stbl)[0].1, leaf(b"stsd", 300));
            let trak = inside(&head, &[b"moov", b"trak"], nth);
            assert_eq!(children(trak)[0].1, leaf(b"tkhd", 84));
            assert_eq!(children(trak)[1].1, leaf(b"edts", 28));
            assert_eq!(children(inside(trak, &[b"mdia"], 0))[0].1, leaf(b"mdhd", 24));
        }
    }

    #[test]
    fn a_moov_behind_the_mdat_costs_one_read_more() {
        let traks = [MOVIE, MOVIE];
        let file = [ftyp(), leaf(b"mdat", 2 << 20), moov(&traks, &[])].concat();
        let (head, log) = head(&file, CHUNK);
        assert_eq!(log.len(), 2, "{log:?}");
        assert_eq!(log[0].at, ftyp().len() as u64 + 8 + (2 << 20), "the moov's first bytes");
        assert_eq!(kinds(inside(&head, &[b"moov"], 0)), ["mvhd", "trak", "trak"]);
        assert_eq!(children(inside(&head, &STBL, 1))[0].1, leaf(b"stsd", 300));
    }

    /// A head the window holds whole is the file's own bytes, every table with it.
    #[test]
    fn a_head_held_whole_is_copied_as_it_is() {
        let small = TrakSpec { samples: 200, ..MOVIE };
        let file = faststart(&[small], &[]);
        let moov_end = ftyp().len() + moov(&[TrakSpec { samples: 200, ..MOVIE }], &[]).len();
        let (head, log) = head(&file, file.len());
        assert!(log.is_empty());
        assert_eq!(head, &file[..moov_end]);
    }

    #[test]
    fn a_fragmented_movie_or_a_cut_file_wants_its_whole_head() {
        let fragmented = faststart(&[MOVIE], &[leaf(b"mvex", 40)]);
        assert_eq!(run(&fragmented, CHUNK).0, Sparse::Whole);
        let moof_first = [ftyp(), leaf(b"moof", 100), moov(&[MOVIE], &[])].concat();
        assert_eq!(run(&moof_first, CHUNK).0, Sparse::Whole);
        let no_moov = [ftyp(), leaf(b"mdat", 5000)].concat();
        assert_eq!(run(&no_moov, CHUNK).0, Sparse::Whole);
        let whole = faststart(&[MOVIE, MOVIE], &[]);
        let second = ftyp().len() + 8 + 108 + trak(&MOVIE).len();
        for cut in [second + 4, second + 200, whole.len() - 300_100] {
            assert_eq!(run(&whole[..cut], CHUNK).0, Sparse::Whole, "cut at {cut}");
        }
        assert_eq!(run(&[], 0).0, Sparse::Whole);
        assert_eq!(run(&whole[..7], 7).0, Sparse::Whole);
    }

    /// Tables ahead of the stsd are hopped over header by header until it is found.
    #[test]
    fn an_stsd_behind_the_tables_is_still_found() {
        let late = TrakSpec { stsd_last: true, ..MOVIE };
        let file = faststart(&[late], &[]);
        let (head, log) = head(&file, CHUNK);
        let stbl = inside(&head, &STBL, 0);
        // the stss is small enough to be held whole and comes as it is
        assert_eq!(kinds(stbl), ["stts", "stss", "stsc", "stsz", "stco", "stsd"]);
        assert_eq!(children(stbl)[5].1, leaf(b"stsd", 300));
        assert!(log.len() <= 5 && log.iter().all(|need| need.len <= CHUNK), "{log:?}");
    }

    #[test]
    fn an_stts_keeps_the_runs_held_and_the_tables_not_reached_are_empty() {
        let spec = TrakSpec { runs: 5000, constant: 1024, ..MOVIE };
        let file = faststart(&[spec], &[]);
        let (head, _) = head(&file, CHUNK);
        let stbl = children(inside(&head, &STBL, 0));
        let stts = stbl[1].1;
        let runs = be32(stts, 12) as usize;
        assert_eq!(runs, STTS_RUNS);
        assert_eq!(stts.len(), 16 + 8 * runs);
        let whole = table(b"stts", 5000, 8);
        assert_eq!(stts[16..], whole[16..16 + 8 * runs], "the first runs as the file has them");
        assert_eq!(stbl[2].1, boxed(b"stsc", &[0; 8]));
        assert_eq!(stbl[3].1, boxed(b"stsz", &[0; 12]), "sizes not reached count none");
        assert_eq!(stbl[4].1, boxed(b"stco", &[0; 8]));
    }

    #[test]
    fn a_table_cut_short_is_written_with_what_it_holds() {
        let cut = |kind: &[u8; 4], body: &[u8]| {
            let mut out = Vec::new();
            (cut_table(&mut out, *kind, body), out)
        };
        let sizes = &stsz(0, 900)[8..];
        assert_eq!(cut(b"stsz", &sizes[..40]), (STSZ, boxed(b"stsz", &[0; 12])));
        assert_eq!(cut(b"stsz", &sizes[..11]), (0, Vec::new()), "its count not held");
        let runs = &table(b"stts", 9, 8)[8..];
        let (bit, out) = cut(b"stts", &runs[..8 + 8 * 3 + 5]);
        assert_eq!((bit, be32(&out, 12), out.len()), (STTS, 3, 16 + 24), "whole runs alone");
        assert_eq!(out[16..], runs[8..32]);
        assert_eq!(cut(b"stts", &runs[..7]), (0, Vec::new()));
        assert_eq!(cut(b"co64", &[0, 0, 0, 0, 0, 0, 9, 9, 1]), (STCO, boxed(b"stco", &[0; 8])));
        assert_eq!(cut(b"stsc", &[]), (STSC, boxed(b"stsc", &[0; 8])));
        assert_eq!(cut(b"ctts", &runs[..40]), (0, Vec::new()), "no table a description reads");
    }

    #[test]
    fn a_name_behind_the_mdia_is_read_and_a_large_udta_left_out() {
        let named = TrakSpec { name: true, ..MOVIE };
        let cover = boxed(b"udta", &leaf(b"covr", 200_000));
        let file = faststart(&[named, MOVIE], &[cover, leaf(b"free", 16)]);
        let (head, log) = head(&file, CHUNK);
        let trak = inside(&head, &[b"moov", b"trak"], 0);
        assert_eq!(kinds(trak), ["tkhd", "edts", "mdia", "udta"]);
        assert_eq!(children(trak)[3].1, boxed(b"udta", &leaf(b"name", 9)));
        assert_eq!(kinds(inside(&head, &[b"moov"], 0)), ["mvhd", "trak", "trak", "free"]);
        assert!(log.iter().map(|need| need.len).sum::<usize>() < 5 * CHUNK, "{log:?}");
    }

    #[test]
    fn a_largesize_header_opens_its_box_all_the_same() {
        let inner = trak(&MOVIE);
        let mut large = vec![0, 0, 0, 1];
        large.extend_from_slice(b"trak");
        large.extend_from_slice(&(inner.len() as u64 + 8).to_be_bytes());
        large.extend_from_slice(&inner[8..]);
        let body = [leaf(b"mvhd", 100), large].concat();
        let file = [ftyp(), boxed(b"moov", &body), leaf(b"mdat", 1000)].concat();
        let (head, _) = head(&file, CHUNK);
        assert_eq!(kinds(inside(&head, &STBL, 0)), ["stsd", "stts", "stsc", "stsz", "stco"]);
    }

    /// Whatever the window holds, the walk ends, asks inside the file and gives the same stsd.
    #[test]
    fn every_window_gives_the_same_description() {
        let file = faststart(&[MOVIE, TrakSpec { name: true, constant: 4, ..MOVIE }], &[]);
        for window in (0..2000).step_by(37).chain([4096, CHUNK, 1 << 20, file.len()]) {
            let (head, log) = head(&file, window);
            assert!(log.len() <= 6, "window {window}: {log:?}");
            let mut asked: Vec<u64> = log.iter().map(|need| need.at).collect();
            asked.dedup();
            assert_eq!(asked.len(), log.len(), "window {window}: a read asked twice");
            for nth in 0..2 {
                let stbl = inside(&head, &STBL, nth);
                assert_eq!(children(stbl)[0].1, leaf(b"stsd", 300), "window {window}");
            }
        }
    }

    #[test]
    fn bytes_of_no_box_are_refused_without_a_read_past_the_file() {
        for seed in 0..200u32 {
            let mut state = seed.wrapping_mul(2_654_435_761) | 1;
            let noise: Vec<u8> = (0..3000)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    state as u8
                })
                .collect();
            let mut file = faststart(&[MOVIE], &[]);
            let at = ftyp().len() + (seed as usize * 7) % 2000;
            file[at..at + 3000].copy_from_slice(&noise);
            let _ = run(&file, 64);
        }
    }
}
