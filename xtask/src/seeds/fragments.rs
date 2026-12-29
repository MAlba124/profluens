//! Fragmented MP4 seeds no encoder at hand writes, the shapes of a `moof` that ISO/IEC 14496-12
//! 8.8 and 8.16 allow, pictures, sound and captions of each kind of text beside them.

use std::path::Path;

use crate::error::Error;
use crate::util;

/// Where the data of a `traf` is counted from (8.8.7).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Base {
    Moof,
    File,
    /// Neither is stated, a later `traf` goes on where the one before ended.
    Chained,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Listed {
    Nowhere,
    /// A `sidx` ahead of each two fragments.
    Sidx,
    /// Those behind one `sidx` that names them.
    Nested,
    Mfra,
}

/// How the `mdat` boxes state their size.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Data {
    Plain,
    /// 64 bits of it.
    Wide,
    /// The last goes on to the end of the file.
    Open,
    /// Each track has its own.
    Apart,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Odd {
    None,
    /// The `moov` holds the samples of the first fragment.
    Hybrid,
    /// A `traf` of a track the `moov` lacks ahead of the others.
    Stray,
    /// Bytes that are no box between two fragments.
    Junk,
    /// A fragment ahead of the `moov`, and the `moov` again behind the last.
    Early,
    /// Every other fragment is of the second sample entry.
    Entries,
    /// The data of the tracks lies in the order opposite to their `traf` boxes, and that of their
    /// runs too.
    Backward,
    /// The sound is the bytes of the pictures.
    Shared,
}

#[derive(Clone, Copy)]
struct Shape {
    name: &'static str,
    base: Base,
    listed: Listed,
    data: Data,
    odd: Odd,
    /// Each fragment states its decode times, else the first alone.
    timed: bool,
    /// The runs a `traf` has, an empty one ahead of each past the first.
    runs: usize,
}

const PLAIN: Shape = Shape {
    name: "plain",
    base: Base::Moof,
    listed: Listed::Sidx,
    data: Data::Plain,
    odd: Odd::None,
    timed: true,
    runs: 1,
};

const SHAPES: [Shape; 16] = [
    PLAIN,
    Shape { name: "nowhere", listed: Listed::Nowhere, ..PLAIN },
    Shape { name: "nested", listed: Listed::Nested, ..PLAIN },
    Shape { name: "mfra", listed: Listed::Mfra, base: Base::Chained, ..PLAIN },
    Shape { name: "offsets", base: Base::File, runs: 3, ..PLAIN },
    Shape { name: "chained", base: Base::Chained, runs: 2, listed: Listed::Nowhere, ..PLAIN },
    Shape { name: "untimed", timed: false, ..PLAIN },
    Shape { name: "untimed_mfra", timed: false, listed: Listed::Mfra, ..PLAIN },
    Shape { name: "wide", data: Data::Wide, listed: Listed::Mfra, ..PLAIN },
    Shape { name: "open", data: Data::Open, ..PLAIN },
    Shape { name: "apart", data: Data::Apart, ..PLAIN },
    Shape { name: "hybrid", odd: Odd::Hybrid, listed: Listed::Mfra, ..PLAIN },
    Shape { name: "stray", odd: Odd::Stray, base: Base::Chained, ..PLAIN },
    Shape { name: "junk", odd: Odd::Junk, listed: Listed::Nowhere, ..PLAIN },
    Shape { name: "early", odd: Odd::Early, listed: Listed::Nowhere, ..PLAIN },
    Shape { name: "entries", odd: Odd::Entries, ..PLAIN },
];

/// Shapes that play a track's bytes twice or its runs turned.
const TURNED: [Shape; 2] = [
    Shape { name: "backward", odd: Odd::Backward, runs: 2, ..PLAIN },
    Shape { name: "shared", odd: Odd::Shared, ..PLAIN },
];

const FRAGMENTS: u32 = 8;
const PICTURES: u32 = 5;
const PICTURE: u32 = 100;
const PACKETS: u32 = 23;
const PACKET: u32 = 1024;
const TRACKS: u32 = 5;
/// A caption starts in every so many fragments.
const CAPTIONS: u32 = 3;

fn be32(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|value| value.to_be_bytes()).collect()
}

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    [&be32(&[8 + body.len() as u32])[..], kind, body].concat()
}

/// `head` is the version above the flags.
fn full(kind: &[u8; 4], head: u32, body: &[u8]) -> Vec<u8> {
    boxed(kind, &[&be32(&[head])[..], body].concat())
}

struct Sample {
    bytes: Vec<u8>,
    ticks: u32,
    key: bool,
    /// Shown so far from its decode time.
    offset: i32,
}

fn caption(track: u32, nth: u32) -> Vec<u8> {
    let text = format!("line {nth}");
    match track {
        3 => [&(text.len() as u16).to_be_bytes()[..], text.as_bytes()].concat(),
        4 => boxed(b"vttc", &boxed(b"payl", text.as_bytes())),
        _ => format!("<tt xmlns=\"http://www.w3.org/ns/ttml\"><body>{text}</body></tt>").into(),
    }
}

/// The samples of `track` in fragment `nth` and the time the first is decoded.
fn samples(track: u32, nth: u32) -> (u32, Vec<Sample>) {
    let bytes = |n: u32, len: usize| vec![(16 * track + n % 16) as u8; len];
    match track {
        1 => {
            let picture = |n: u32| Sample {
                bytes: bytes(n, if n == 0 { 40 } else { 12 }),
                ticks: PICTURE,
                key: n == 0 && nth.is_multiple_of(2),
                offset: [0, 200, -100, -100, 0][n as usize % 5],
            };
            (100 + nth * PICTURES * PICTURE, (0..PICTURES).map(picture).collect())
        }
        2 => {
            let packet = |n| Sample { bytes: bytes(n, 6), ticks: PACKET, key: true, offset: 0 };
            (nth * PACKETS * PACKET, (0..PACKETS).map(packet).collect())
        }
        _ => {
            let shown = nth % CAPTIONS == track % CAPTIONS;
            let gap: &[u8] = match track {
                3 => &[0, 0],
                4 => b"\0\0\0\x08vtte",
                _ => &[],
            };
            let bytes = if shown { caption(track, nth) } else { gap.to_vec() };
            let ticks = PICTURES * PICTURE;
            (nth * ticks, vec![Sample { bytes, ticks, key: true, offset: 0 }])
        }
    }
}

fn entry(track: u32) -> Vec<u8> {
    let body = |len: usize| {
        let mut body = vec![0u8; len];
        body[7] = 1;
        body
    };
    match track {
        1 => {
            let mut vp09 = body(78);
            vp09[24..28].copy_from_slice(&[0, 64, 0, 48]);
            boxed(b"vp09", &vp09)
        }
        2 => {
            let mut opus = body(28);
            opus[16..20].copy_from_slice(&[0, 2, 0, 16]);
            opus[24..26].copy_from_slice(&48_000u16.to_be_bytes());
            opus.extend(boxed(b"dOps", &[0, 2, 0, 0, 0, 0, 0xBB, 0x80, 0, 0, 0]));
            boxed(b"Opus", &opus)
        }
        3 => boxed(b"tx3g", &body(38)),
        4 => boxed(b"wvtt", &[body(8), boxed(b"vttC", b"WEBVTT")].concat()),
        _ => boxed(b"stpp", &[&body(8)[..], b"http://www.w3.org/ns/ttml\0\0\0"].concat()),
    }
}

/// The tables of `track`, those of fragment 0 where its data lies at `data`.
fn tables(track: u32, entries: u32, data: Option<u32>) -> Vec<u8> {
    let mut stsd = be32(&[entries]);
    for nth in 0..entries {
        let mut entry = entry(track);
        if track == 1 {
            // wider by the entry
            entry[8 + 25] += 16 * nth as u8;
        }
        stsd.extend(entry);
    }
    let own = samples(track, 0).1;
    let (count, first) = (own.len() as u32, own.first().map_or(0, |sample| sample.ticks));
    let sizes: Vec<u32> = own.iter().map(|sample| sample.bytes.len() as u32).collect();
    let [stts, stsz, stsc, stco] = match data {
        Some(at) => [
            be32(&[1, count, first]),
            be32(&[&[0, count][..], &sizes].concat()),
            be32(&[1, 1, count, 1]),
            be32(&[1, at]),
        ],
        None => [be32(&[0]), be32(&[0, 0]), be32(&[0]), be32(&[0])],
    };
    [
        full(b"stsd", 0, &stsd),
        full(b"stts", 0, &stts),
        full(b"stsz", 0, &stsz),
        full(b"stsc", 0, &stsc),
        full(b"stco", 0, &stco),
    ]
    .concat()
}

fn scale(track: u32) -> u32 {
    if track == 2 { 48_000 } else { 1000 }
}

/// `ftyp` and `moov`, the first fragment's samples in its tables from `data` on.
fn init(shape: &Shape, data: Option<u32>) -> Vec<u8> {
    let entries = if shape.odd == Odd::Entries { 2 } else { 1 };
    let mvhd = [be32(&[0, 0, 1000, 0]), vec![0; 80]].concat();
    let mut moov = full(b"mvhd", 0, &mvhd);
    let (mut trex, mut at) = (Vec::new(), data);
    for track in 1..=TRACKS {
        let mut tkhd = be32(&[0, 0, track, 0, 0]);
        tkhd.extend([0; 60]);
        let handler: &[u8; 4] = match track {
            1 => b"vide",
            2 => b"soun",
            5 => b"subt",
            _ => b"text",
        };
        let hdlr = [&[0; 4][..], handler, &[0; 13]].concat();
        let stbl = boxed(b"stbl", &tables(track, entries, at));
        let held: usize = samples(track, 0).1.iter().map(|sample| sample.bytes.len()).sum();
        at = at.map(|at| at + held as u32);
        let mdia = [
            full(b"mdhd", 0, &be32(&[0, 0, scale(track), 0, 0x55c4_0000])),
            full(b"hdlr", 0, &hdlr),
            boxed(b"minf", &stbl),
        ];
        let trak = [full(b"tkhd", 7, &tkhd), boxed(b"mdia", &mdia.concat())];
        moov.extend(boxed(b"trak", &trak.concat()));
        trex.extend(full(b"trex", 0, &be32(&[track, 1, 0, 0, 0])));
    }
    moov.extend(boxed(b"mvex", &trex));
    [boxed(b"ftyp", b"iso6\0\0\0\0iso6"), boxed(b"moov", &moov)].concat()
}

/// The `moof` of fragment `nth` at byte `at`, the data of each track at its byte in `data`.
fn moof(shape: &Shape, nth: u32, at: u32, data: &[u32]) -> Vec<u8> {
    let mut body = full(b"mfhd", 0, &be32(&[nth + 1]));
    if shape.odd == Odd::Stray {
        let tfhd = full(b"tfhd", 0x10, &be32(&[99, 4]));
        let trun = full(b"trun", 1, &be32(&[2, data[0] - at]));
        body.extend(boxed(b"traf", &[tfhd, trun].concat()));
    }
    for track in 1..=TRACKS {
        let (dts, own) = samples(track, nth);
        let place = data[track as usize - 1];
        let (mut flags, mut fields) = (0, be32(&[track]));
        match shape.base {
            Base::Moof => flags |= 0x02_0000,
            Base::File => {
                flags |= 1;
                fields.extend(be32(&[0, place]));
            }
            Base::Chained => {}
        }
        if shape.odd == Odd::Entries {
            flags |= 2;
            fields.extend(be32(&[1 + nth % 2]));
        }
        let mut traf = full(b"tfhd", flags, &fields);
        if shape.timed || nth == 0 {
            traf.extend(full(b"tfdt", 0, &be32(&[dts])));
        }
        let mut from = match shape.base {
            Base::File => 0,
            _ => place - at,
        };
        let runs: Vec<&[Sample]> = own.chunks(own.len().div_ceil(shape.runs).max(1)).collect();
        let len = |run: &[Sample]| run.iter().map(|sample| sample.bytes.len() as u32).sum::<u32>();
        let mut behind: u32 = runs.iter().map(|run| len(run)).sum();
        for (n, run) in runs.iter().enumerate() {
            let backward = shape.odd == Odd::Backward;
            // the first run of a chained traf goes on from the one before
            let first = track == 1 && shape.odd != Odd::Stray;
            let stated = backward || (n == 0 && (shape.base != Base::Chained || first));
            behind -= len(run);
            let mut trun = be32(&[run.len() as u32]);
            if stated {
                trun.extend(be32(&[if backward { from + behind } else { from }]));
            }
            for sample in *run {
                let flags = if sample.key { 0x0200_0000 } else { 0x0101_0000 };
                trun.extend(be32(&[sample.ticks, sample.bytes.len() as u32, flags]));
                trun.extend(sample.offset.to_be_bytes());
            }
            if n > 0 {
                traf.extend(full(b"trun", 0, &be32(&[0])));
            }
            traf.extend(full(b"trun", 0x0100_0F00 | u32::from(stated), &trun));
            from += u32::from(!backward) * len(run);
        }
        if track == 2 {
            // a roll of one packet (10.1)
            traf.extend(full(
                b"sgpd",
                0x0100_0000,
                &[&b"roll"[..], &be32(&[2, 1]), &[0xFF; 2]].concat(),
            ));
            traf.extend(full(
                b"sbgp",
                0,
                &[&b"roll"[..], &be32(&[1, own.len() as u32, 0x1_0001])].concat(),
            ));
        }
        body.extend(boxed(b"traf", &traf));
    }
    boxed(b"moof", &body)
}

/// The bytes of `track` in fragment `nth` as they are stored.
fn stored(shape: &Shape, track: u32, nth: u32) -> Vec<u8> {
    let own = samples(track, nth).1;
    let mut runs: Vec<&[Sample]> = own.chunks(own.len().div_ceil(shape.runs).max(1)).collect();
    if shape.odd == Odd::Backward {
        runs.reverse();
    }
    runs.into_iter().flatten().flat_map(|sample| sample.bytes.iter().copied()).collect()
}

/// Fragment `nth` to lie at byte `at`.
fn fragment(shape: &Shape, nth: u32, at: u32) -> Vec<u8> {
    let bytes: Vec<Vec<u8>> = (1..=TRACKS).map(|track| stored(shape, track, nth)).collect();
    let head: u32 = if shape.data == Data::Wide { 16 } else { 8 };
    let len = moof(shape, nth, at, &[at; TRACKS as usize]).len() as u32;
    let mut data = Vec::new();
    let mut to = at + len + head + if shape.odd == Odd::Stray { 8 } else { 0 };
    let mut order: Vec<usize> = (0..TRACKS as usize).collect();
    if shape.odd == Odd::Backward {
        order.reverse();
    }
    let mut places = vec![0; TRACKS as usize];
    for &track in &order {
        places[track] = to;
        to += bytes[track].len() as u32 + if shape.data == Data::Apart { 8 } else { 0 };
    }
    if shape.odd == Odd::Shared {
        places[1] = places[0];
    }
    if shape.odd == Odd::Stray {
        places[0] -= 8;
    }
    let mut out = moof(shape, nth, at, &places);
    if shape.odd == Odd::Stray {
        data.extend([0xEE; 8]);
    }
    if shape.data == Data::Apart {
        order.iter().for_each(|&track| out.extend(boxed(b"mdat", &bytes[track])));
        return out;
    }
    order.iter().for_each(|&track| data.extend(&bytes[track]));
    match shape.data {
        Data::Wide => {
            out.extend(be32(&[1]));
            out.extend(b"mdat");
            out.extend((16 + data.len() as u64).to_be_bytes());
        }
        Data::Open if nth + 1 == FRAGMENTS => {
            out.extend(be32(&[0]));
            out.extend(b"mdat");
        }
        _ => {
            out.extend(be32(&[8 + data.len() as u32]));
            out.extend(b"mdat");
        }
    }
    out.extend(data);
    out
}

/// References to `sizes`, `nested` ones to other `sidx` boxes.
fn sidx(first: u32, sizes: &[u32], nested: bool) -> Vec<u8> {
    let lasts = PICTURES * PICTURE * if nested { 2 } else { 1 };
    let mut body = be32(&[1, 1000, first, 0, sizes.len() as u32]);
    for (nth, size) in sizes.iter().enumerate() {
        // every other fragment starts with a key
        let sap = if nested || nth.is_multiple_of(2) { 0x9000_0000 } else { 0 };
        body.extend(be32(&[size | u32::from(nested) << 31, lasts, sap]));
    }
    full(b"sidx", 0, &body)
}

fn mfra(at: &[u32]) -> Vec<u8> {
    let mut tables = Vec::new();
    for track in 1..=2 {
        let mut rows = Vec::new();
        for (nth, at) in at.iter().enumerate().filter(|(nth, _)| track == 2 || nth % 2 == 0) {
            rows.extend(be32(&[samples(track, nth as u32).0, *at]));
            rows.extend([1, 1, 1]);
        }
        let head = be32(&[track, 0, rows.len() as u32 / 11]);
        tables.extend(full(b"tfra", 0, &[head, rows].concat()));
    }
    let mfro = full(b"mfro", 0, &be32(&[tables.len() as u32 + 24]));
    boxed(b"mfra", &[tables, mfro].concat())
}

fn file(shape: &Shape) -> Vec<u8> {
    let mut out = Vec::new();
    if shape.odd == Odd::Early {
        out.extend(fragment(shape, 0, 0));
    }
    let hybrid = shape.odd == Odd::Hybrid;
    let len = init(shape, None).len() as u32;
    // rows of the tables make the head of a hybrid file longer
    let whole = if hybrid { init(shape, Some(0)).len() as u32 } else { len };
    out.extend(init(shape, hybrid.then_some(whole + 8)));
    if hybrid {
        let data: Vec<u8> = (1..=TRACKS).flat_map(|track| stored(shape, track, 0)).collect();
        out.extend(boxed(b"mdat", &data));
    }
    let numbers: Vec<u32> = (u32::from(hybrid)..FRAGMENTS).collect();
    let sized = |pair: &[u32]| -> Vec<u32> {
        // a size does not depend on the place
        pair.iter().map(|nth| fragment(shape, *nth, 0).len() as u32).collect()
    };
    let first = |nth: u32| samples(1, nth).0;
    if shape.listed == Listed::Nested {
        let own = |pair: &[u32]| {
            sidx(0, &sized(pair), false).len() as u32 + sized(pair).iter().sum::<u32>()
        };
        let sizes: Vec<u32> = numbers.chunks(2).map(own).collect();
        out.extend(sidx(first(0), &sizes, true));
    }
    let mut places = Vec::new();
    for pair in numbers.chunks(2) {
        if matches!(shape.listed, Listed::Sidx | Listed::Nested) {
            out.extend(sidx(first(pair[0]), &sized(pair), false));
        }
        for &nth in pair {
            if shape.odd == Odd::Junk && nth == 3 {
                out.extend([0xFF; 21]);
            }
            places.push(out.len() as u32);
            out.extend(fragment(shape, nth, out.len() as u32));
        }
    }
    if shape.listed == Listed::Mfra {
        out.extend(mfra(&places));
    }
    if shape.odd == Odd::Early {
        out.extend(init(shape, None));
    }
    out
}

/// Seeds written by hand into `raw/mp4`.
pub fn mp4(raw: &Path) -> Result<(), Error> {
    for shape in SHAPES.iter().chain(&TURNED) {
        let path = raw.join(format!("mp4/moof_{}.mp4", shape.name));
        util::write(&path, &file(shape))?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The kind and the size of each box of `file` up to the first that is none.
    fn walk(file: &[u8]) -> Vec<([u8; 4], usize)> {
        let (mut at, mut out) = (0usize, Vec::new());
        while let Some(head) = file.get(at..at + 8) {
            let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
            let size = match size {
                0 => file.len() - at,
                1 => u64::from_be_bytes(file[at + 8..at + 16].try_into().unwrap()) as usize,
                size => size,
            };
            out.push(([head[4], head[5], head[6], head[7]], size));
            at += size;
        }
        assert!(at >= file.len(), "the boxes fill the file");
        out
    }

    #[test]
    fn the_boxes_of_each_shape_fill_its_file() {
        for shape in SHAPES.iter().chain(&TURNED).filter(|shape| shape.odd != Odd::Junk) {
            let boxes = walk(&file(shape));
            let count = |kind: &[u8; 4]| boxes.iter().filter(|(own, _)| own == kind).count();
            let more = usize::from(shape.odd == Odd::Early);
            let fewer = usize::from(shape.odd == Odd::Hybrid);
            assert_eq!(count(b"moof"), FRAGMENTS as usize + more - fewer, "{}", shape.name);
        }
    }
}
