//! What a fragment of an MP4 movie may state and where it may be damaged (ISO/IEC 14496-12 8.8),
//! through `Mp4Reader`. The seeks are in `mp4_fragment_seeks`.

#![cfg(feature = "mp4_demux")]
// Tests own their fixtures.
#![allow(clippy::disallowed_methods)]

use profluens_containers::mp4::reader::ResolvedSample;
use profluens_containers::mp4::{Mp4Error, Mp4Reader};

const SYNC: u32 = 0x0200_0000;
const DELTA: u32 = 0x0101_0000;
const TEXT: u32 = 3;

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = ((8 + body.len()) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

fn full(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    boxed(kind, &[&[0u8; 4][..], body].concat())
}

fn be32(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

/// `held` samples of 4 octets and 100 ticks lie in one chunk at octet 28.
fn trak(id: u32, handler: &[u8; 4], entries: &[Vec<u8>], held: u32) -> Vec<u8> {
    let tkhd = [be32(&[0, 0, id, 0, 0]), vec![0u8; 60]].concat();
    let mdhd = be32(&[0, 0, 1000, 0, 0x55c4_0000]);
    let hdlr = [&[0u8; 4][..], handler, &[0u8; 13]].concat();
    let stsd = [be32(&[entries.len() as u32]), entries.concat()].concat();
    let rows = usize::from(held > 0);
    let stbl = [
        full(b"stsd", &stsd),
        full(b"stts", &be32(&[rows as u32, held, 100][..1 + 2 * rows])),
        full(b"stsz", &be32(&[4, held])),
        full(b"stsc", &be32(&[rows as u32, 1, held, 1][..1 + 3 * rows])),
        full(b"stco", &be32(&[rows as u32, 28][..1 + rows])),
    ];
    let minf = boxed(b"minf", &boxed(b"stbl", &stbl.concat()));
    let mdia = boxed(b"mdia", &[full(b"mdhd", &mdhd), full(b"hdlr", &hdlr), minf].concat());
    boxed(b"trak", &[full(b"tkhd", &tkhd), mdia].concat())
}

/// Two picture tracks of two sample entries, 64 and 128 wide, and a text track. The `trex` of the
/// second track names its second entry.
fn head() -> Vec<u8> {
    head_of(0, *b"vp09")
}

/// The first entry of each picture track is of `first`, and the `moov` holds `held` samples of the
/// first track.
fn head_of(held: u32, first: [u8; 4]) -> Vec<u8> {
    let of = |kind: &[u8; 4], width: u8| {
        let mut entry = vec![0u8; 78];
        entry[7] = 1;
        entry[24..28].copy_from_slice(&[0, width, 0, 48]);
        boxed(kind, &entry)
    };
    let tx3g = boxed(b"tx3g", &[&[0, 0, 0, 0, 0, 0, 0, 1][..], &[0u8; 30]].concat());
    let trex = |id: u32, entry: u32| full(b"trex", &be32(&[id, entry, 100, 4, 0]));
    let moov = [
        full(b"mvhd", &[be32(&[0, 0, 1000, 0]), vec![0u8; 80]].concat()),
        trak(1, b"vide", &[of(&first, 64), of(b"vp09", 128)], held),
        trak(2, b"vide", &[of(&first, 64), of(b"vp09", 128)], 0),
        trak(TEXT, b"text", &[tx3g], 0),
        boxed(b"mvex", &[trex(1, 1), trex(2, 2), trex(TEXT, 1)].concat()),
    ];
    let held = (0..held * 4).map(|octet| octet as u8).collect::<Vec<u8>>();
    let held = if held.is_empty() { held } else { boxed(b"mdat", &held) };
    [boxed(b"ftyp", b"isom\0\0\0\0isom"), held, boxed(b"moov", &moov.concat())].concat()
}

/// A run of a track, its data `at` octets into the `mdat`.
struct Run<'a> {
    track: u32,
    /// The decode time of the first sample, None for none stated.
    time: Option<u32>,
    entry: Option<u32>,
    at: i32,
    /// The ticks, the octets and the flags of each sample.
    rows: &'a [[u32; 3]],
}

const RUN: Run<'static> = Run { track: 1, time: Some(0), entry: None, at: 0, rows: &[] };

fn moof(runs: &[Run<'_>], gap: i32) -> Vec<u8> {
    let made = |data: i32| {
        let trafs = runs.iter().map(|run| {
            let mut tfhd = be32(&[0x0002_0000 | (run.entry.map_or(0, |_| 2)), run.track]);
            run.entry.iter().for_each(|entry| tfhd.extend(be32(&[*entry])));
            let tfdt = run.time.map_or(Vec::new(), |time| full(b"tfdt", &be32(&[time])));
            let head = be32(&[0x0701, run.rows.len() as u32, (data + run.at) as u32]);
            let trun = [head, be32(run.rows.as_flattened())].concat();
            boxed(b"traf", &[boxed(b"tfhd", &tfhd), tfdt, boxed(b"trun", &trun)].concat())
        });
        let mfhd = full(b"mfhd", &be32(&[1]));
        boxed(b"moof", &std::iter::once(mfhd).chain(trafs).collect::<Vec<_>>().concat())
    };
    made(made(0).len() as i32 + 8 + gap)
}

/// An `mdat` of octets that each say where they lie.
fn mdat(octets: u8) -> Vec<u8> {
    boxed(b"mdat", &(0..octets).collect::<Vec<u8>>())
}

/// The track, the decode time and the first octet of a sample.
type Row = (usize, i64, u8);

struct Read {
    rows: Vec<Row>,
    spans: Vec<Option<i64>>,
    /// The width of the entry each sample is of.
    widths: Vec<u32>,
    kinds: Vec<[u8; 4]>,
    sync: Vec<bool>,
    hidden: Vec<bool>,
    errors: Vec<Mp4Error>,
    lost: bool,
}

fn read_in(chunk: usize, head: &[u8], parts: &[Vec<u8>]) -> Read {
    let file = [head, &parts.concat()].concat();
    let mut reader = Mp4Reader::new(&file).expect("the head resolves");
    let (mut rows, mut spans) = (Vec::new(), Vec::new());
    let (mut widths, mut kinds) = (Vec::new(), Vec::new());
    let (mut sync, mut hidden, mut errors) = (Vec::new(), Vec::new(), Vec::new());
    let mut pieces = file.chunks(chunk);
    loop {
        let piece = pieces.next();
        match piece {
            Some(piece) => reader.push_bytes(piece),
            None => reader.finish(),
        }
        while let Some(sample) = reader.next_sample() {
            let first = sample.payload.data().first().copied().expect("no sample is empty");
            rows.push((sample.track_index, sample.dts, first));
            spans.push(sample.span);
            let track = &reader.tracks()[sample.track_index];
            widths.push(track.entry_at(sample.entry).width);
            kinds.push(track.entry_at(sample.entry).kind);
            sync.push(sample.sync);
            hidden.push(sample.hidden);
        }
        errors.extend(reader.take_error());
        if piece.is_none() {
            break;
        }
    }
    let lost = reader.is_lost();
    Read { rows, spans, widths, kinds, sync, hidden, errors, lost }
}

/// The file cut up in every way reads alike.
fn read(parts: &[Vec<u8>]) -> Read {
    read_behind(&head(), parts)
}

fn read_behind(head: &[u8], parts: &[Vec<u8>]) -> Read {
    let whole = read_in(1 << 20, head, parts);
    for chunk in [1, 7, 64] {
        let cut = read_in(chunk, head, parts);
        assert_eq!((&cut.rows, &cut.spans), (&whole.rows, &whole.spans), "in {chunk} octets");
        assert_eq!(cut.errors, whole.errors, "in {chunk} octets");
    }
    whole
}

/// A picture at `time` in a fragment of its own.
fn picture(time: u32) -> Vec<u8> {
    let run = Run { time: Some(time), rows: &[[100, 4, SYNC]], ..RUN };
    [moof(&[run], 0), mdat(4)].concat()
}

/// Octets that are no box part two fragments. The next is found by its `moof` and `mfhd`.
#[test]
fn the_next_fragment_is_found_behind_octets_that_are_no_box() {
    let small = [be32(&[4]), b"junk".to_vec(), vec![0x5A; 21]].concat();
    let unnamed = [be32(&[4000]), vec![1, 2, 3, 4], vec![0x5A; 5000]].concat();
    // the word alone makes no fragment
    let word = [be32(&[3]), b"moofmoof moof".to_vec()].concat();
    for junk in [small, unnamed, word] {
        let read = read(&[picture(0), junk, picture(500), picture(600)]);
        assert_eq!(read.rows, [(0, 0, 0), (0, 500, 0), (0, 600, 0)]);
        assert!(matches!(read.errors[..], [Mp4Error::Box(_)]), "{:?}", read.errors);
        assert!(!read.lost);
    }
}

/// A box of a kind not known that states too large a size runs over the fragments behind it.
#[test]
fn a_box_that_runs_over_a_fragment_does_not_hide_it() {
    let over = |kind: &[u8; 4]| [be32(&[0x4000_0000]), kind.to_vec(), vec![0x5A; 40]].concat();
    for kind in [b"Zmoo", b"sidx"] {
        let read = read(&[picture(0), over(kind), picture(500), picture(600)]);
        assert_eq!(read.rows, [(0, 0, 0), (0, 500, 0), (0, 600, 0)]);
        assert!(matches!(read.errors[..], [Mp4Error::Box(_)]), "{:?}", read.errors);
    }
    let mut large = picture(400);
    let size = large.len() - 12;
    large[size..size + 4].copy_from_slice(&be32(&[0x4000_0000]));
    let hidden = read(&[picture(0), large, picture(500), picture(600)]);
    assert_eq!(hidden.rows, [(0, 0, 0), (0, 400, 0), (0, 500, 0), (0, 600, 0)]);
    assert!(matches!(hidden.errors[..], [Mp4Error::Box(_)]), "{:?}", hidden.errors);
    // whole, with nothing in it
    let read = read(&[picture(0), boxed(b"abcd", &[0x5A; 6000]), picture(500)]);
    assert_eq!((read.rows.len(), read.errors.len()), (2, 0));
}

/// An editor frees what it leaves out, a fragment in a `free` box is no part of the movie.
#[test]
fn a_fragment_in_a_free_box_is_not_played() {
    let read = read(&[picture(0), boxed(b"free", &picture(500)), picture(600)]);
    assert_eq!(read.rows, [(0, 0, 0), (0, 600, 0)]);
    assert_eq!(read.errors, []);
}

/// A box of size 0 goes on to the end of its segment (4.2), the next one is read from its start.
#[test]
fn a_box_to_the_end_of_a_segment_is_no_damage() {
    let mut reader = Mp4Reader::new(&head()).expect("the head resolves");
    let open = [be32(&[0]), b"emsg".to_vec(), vec![0x5A; 40]].concat();
    for segment in [[picture(0), open].concat(), picture(500)] {
        reader.mark(false, None, None);
        reader.push_bytes(&segment);
        assert!(reader.next_sample().is_some());
        assert!(reader.next_sample().is_none());
        assert_eq!(reader.take_error(), None);
    }
}

/// A stretch never written, as a recorder that sets a file's size ahead leaves, is no damage.
#[test]
fn zeroes_between_fragments_are_passed_over() {
    let read = read(&[picture(0), vec![0; 4099], picture(500), vec![0; 64]]);
    assert_eq!((read.rows.len(), read.errors.len()), (2, 0));
}

/// Damage in one `traf` leaves the samples of the others.
#[test]
fn a_traf_that_does_not_hold_together_leaves_the_others() {
    let past = Run { at: 4000, rows: &[[100, 4, SYNC]], ..RUN };
    let sound = Run { track: 2, rows: &[[100, 4, SYNC], [100, 4, DELTA]], ..RUN };
    let mut broken = moof(&[RUN, Run { track: 2, ..sound }], 0);
    // the first tfhd cut before its track
    let tfhd = broken.windows(4).position(|kind| kind == b"tfhd").unwrap();
    broken[tfhd..tfhd + 4].copy_from_slice(b"free");
    for head in [broken, moof(&[past, sound], 0)] {
        let read = read(&[head, mdat(8), picture(900)]);
        assert_eq!(read.rows, [(1, 0, 0), (1, 100, 4), (0, 900, 0)]);
        assert_eq!(read.errors.len(), 1, "{:?}", read.errors);
    }
}

/// Two tracks may name the same octets (8.8.8 states no more than where a run lies). A `moof`
/// that names them over and over is cut at as many as its `mdat` holds.
#[test]
fn tracks_that_share_their_octets_both_play() {
    let rows = &[[100, 4, SYNC], [100, 4, SYNC]];
    let two = [Run { rows, ..RUN }, Run { track: 2, at: 4, rows, ..RUN }];
    let shared = read(&[moof(&two, 0), mdat(16)]);
    assert_eq!(shared.rows, [(0, 0, 0), (0, 100, 4), (1, 0, 4), (1, 100, 8)]);
    assert_eq!(shared.errors, []);

    let greedy: Vec<Run<'_>> = (0..9).map(|_| Run { rows: &[[100, 4, SYNC]], ..RUN }).collect();
    let cut = read(&[moof(&greedy, 0), mdat(8)]);
    assert_eq!((cut.rows.len(), cut.errors.len()), (2, 1));
}

/// A `tfhd` names the sample entry of its samples, else the `trex` does (8.8.3, 8.8.7).
#[test]
fn a_fragment_names_the_entry_of_its_samples() {
    let rows = &[[100, 4, SYNC]];
    let of = |time: u32, entry: Option<u32>| Run { time: Some(time), entry, rows, ..RUN };
    let second = Run { track: 2, at: 4, ..of(0, None) };
    let parts = [
        moof(&[of(0, None), second], 0),
        mdat(8),
        moof(&[of(100, Some(2))], 0),
        mdat(4),
        moof(&[of(200, Some(1))], 0),
        mdat(4),
        // no such entry, the first stands in
        moof(&[of(300, Some(9))], 0),
        mdat(4),
    ];
    let read = read(&parts);
    assert_eq!(read.widths, [64, 128, 128, 64, 64]);
    assert_eq!(read.errors, []);
}

/// A sample that depends on others is no key where its writer leaves `sample_is_non_sync_sample`
/// clear (8.6.4.3).
#[test]
fn a_sample_that_depends_on_others_is_no_key() {
    let rows = &[[100, 4, SYNC], [100, 4, 0x0100_0000], [100, 4, 0], [100, 4, 0x0001_0000]];
    let read = read(&[moof(&[Run { rows, ..RUN }], 0), mdat(16)]);
    assert_eq!(read.sync, [true, false, true, false]);
}

/// A caption lasts as long as its row says. A row of no octets behind it is a gap, not read.
#[test]
fn a_caption_ends_where_a_gap_of_no_octets_starts() {
    let rows = &[[200, 4, SYNC], [5000, 0, SYNC], [300, 4, SYNC]];
    let read = read(&[moof(&[Run { track: TEXT, rows, ..RUN }], 0), mdat(8)]);
    assert_eq!(read.rows, [(2, 0, 0), (2, 5200, 4)]);
    assert_eq!(read.spans, [Some(200), Some(300)]);
}

/// An `mdat` that ends ahead of the runs still to come is passed over, and they keep their times.
#[test]
fn runs_behind_an_mdat_of_none_of_them_are_read_in_theirs() {
    let of = |track: u32, at: i32| Run { track, at, rows: &[[100, 4, SYNC], [100, 4, 0]], ..RUN };
    // the first starts at octet 0, the header of each mdat is 8
    let far = Run { time: None, ..of(1, 48) };
    let read = read(&[moof(&[of(1, 0), far, of(2, 56)], 0), mdat(8), mdat(8), mdat(8), mdat(16)]);
    assert_eq!(read.errors, []);
    assert!(!read.lost);
    let own = [(0, 0, 0), (0, 100, 4), (0, 200, 0), (0, 300, 4)];
    assert_eq!(read.rows, [&own[..], &[(1, 0, 8), (1, 100, 12)]].concat());
}

/// A run whose `mdat` never comes is said, those of the `mdat` read are out.
#[test]
fn a_fragment_whose_last_mdat_is_missing_is_said() {
    let rows = &[[100, 4, SYNC]];
    let runs = [Run { rows, ..RUN }, Run { track: 2, at: 12, rows, ..RUN }];
    let whole = read(&[moof(&runs, 0), mdat(4), mdat(4)]);
    assert_eq!((whole.rows.len(), whole.errors.len()), (2, 0));
    for behind in [Vec::new(), picture(500)] {
        let cut = read(&[moof(&runs, 0), mdat(4), behind.clone()]);
        assert_eq!(cut.rows.len(), 1 + usize::from(!behind.is_empty()));
        assert_eq!(cut.errors, [Mp4Error::Inconsistent("a sample outside its mdat")]);
    }
}

/// Without a `tfdt` each track goes on where it ended, also over a fragment read in several `mdat`
/// boxes, and one that states its time back starts there (8.8.12).
#[test]
fn decode_times_go_on_over_several_mdats_and_step_back_where_stated() {
    let rows = &[[100, 4, SYNC], [50, 4, SYNC]];
    let runs = |time: Option<u32>| {
        moof(&[Run { time, rows, ..RUN }, Run { track: 2, time, at: 16, rows, ..RUN }], 0)
    };
    let parts = [runs(Some(1000)), runs(None), runs(Some(10))]
        .map(|moof| [moof, mdat(8), mdat(8)].concat());
    let read = read(&parts);
    let times: Vec<i64> = read.rows.iter().filter(|row| row.0 == 1).map(|row| row.1).collect();
    assert_eq!(times, [1000, 1100, 1150, 1250, 10, 110]);
    assert_eq!(read.rows.len(), 12);
    assert_eq!(read.errors, []);
}

/// A fragment that starts inside the last one (8.8.12) is decoded from its key and shown from
/// where that one ended, so no stamp shown goes back.
#[test]
fn a_fragment_that_overlaps_the_last_is_shown_from_its_end_on() {
    let rows = &[[100, 4, SYNC], [100, 4, DELTA], [100, 4, DELTA], [100, 4, DELTA]];
    let at = |time: u32| [moof(&[Run { time: Some(time), rows, ..RUN }], 0), mdat(16)].concat();
    let shown = |from: u32| {
        let read = read(&[at(1000), at(from)]);
        assert_eq!((read.rows.len(), read.errors.len()), (8, 0));
        let rows = read.rows.iter().zip(&read.hidden).filter(|(_, hidden)| !**hidden);
        rows.map(|(row, _)| row.1).collect::<Vec<_>>()
    };
    let on = |from: u32| {
        [1000, 1100, 1200, 1300].into_iter().chain((0..4).map(move |n| i64::from(from + n * 100)))
    };
    assert_eq!(shown(1200), [1000, 1100, 1200, 1300, 1400, 1500]);
    // half a picture stays up
    assert_eq!(shown(1250), [1000, 1100, 1200, 1300, 1350, 1450, 1550]);
    // a time rounded, one behind, one said twice and a source that starts over play whole
    for from in [1399, 1400, 1000, 0, 950] {
        assert_eq!(shown(from), on(from).collect::<Vec<_>>(), "from {from}");
    }
}

/// QuickTime records the first samples in the `moov` and states no `tfdt` behind it. A fragment
/// goes on where all samples before it end, those of the `moov` too (8.8.12).
#[test]
fn a_fragment_without_a_time_goes_on_behind_the_samples_of_the_moov() {
    let rows = &[[100, 4, SYNC]];
    let next = |track: u32| [moof(&[Run { track, time: None, rows, ..RUN }], 0), mdat(4)].concat();
    let read = read_behind(&head_of(3, *b"vp09"), &[next(1), next(2), next(1)]);
    let times: Vec<(usize, i64)> = read.rows.iter().map(|row| (row.0, row.1)).collect();
    assert_eq!(times, [(0, 0), (0, 100), (0, 200), (0, 300), (1, 0), (0, 400)]);
}

/// A clear start of an encrypted movie names its second entry. The track is of the one that plays.
#[test]
fn a_track_is_of_the_first_entry_that_is_known() {
    let of = |time: u32, entry: Option<u32>| {
        let run = Run { time: Some(time), entry, rows: &[[100, 4, SYNC]], ..RUN };
        [moof(&[run], 0), mdat(4)].concat()
    };
    let head = head_of(0, *b"encv");
    let reader = Mp4Reader::new(&head).expect("the head resolves");
    assert_eq!(reader.tracks()[0].entry_at(0).family, "vp9");
    let read = read_behind(&head, &[of(0, Some(2)), of(100, Some(1)), of(200, None)]);
    // an unknown entry has no size
    assert_eq!(read.widths[0], 128);
    assert_eq!(read.kinds, [*b"vp09", *b"encv", *b"encv"]);
}

/// A `trex` that names no entry leaves the track to the last of its first entry's format.
#[test]
fn a_default_past_the_last_entry_is_of_the_last_alike() {
    for (first, width, named) in [(*b"vp09", 128, 2), (*b"vp08", 64, 1)] {
        let mut head = head_of(0, first);
        let trex = head.windows(4).position(|kind| kind == b"trex").expect("a trex");
        head[trex + 12..trex + 16].copy_from_slice(&1024u32.to_be_bytes());
        let reader = Mp4Reader::new(&head).expect("the head resolves");
        assert_eq!(reader.tracks()[0].entry_at(0).width, width);
        let run = Run { entry: Some(named), rows: &[[100, 4, SYNC]], ..RUN };
        let read = read_behind(&head, &[moof(&[run], 0), mdat(4)]);
        assert_eq!((read.widths, read.errors), (vec![width], vec![]));
    }
}

/// Two movies in one file, each with its own `moov`. A seek back reads the first by its own.
#[test]
fn a_seek_back_over_a_second_moov_reads_the_first_part_by_its_own() {
    let other = head_of(0, *b"vp08");
    let file = [picture(0), head(), picture(100), other, picture(0)].concat();
    let mut reader = Mp4Reader::new(&file).expect("the head resolves");
    let kinds = |reader: &mut Mp4Reader, from: usize| {
        reader.push_bytes(&file[from..]);
        let mut kinds = Vec::new();
        while let Some(sample) = reader.next_sample() {
            kinds.push(reader.tracks()[sample.track_index].entry_at(sample.entry).kind);
        }
        assert_eq!(reader.take_error(), None);
        kinds
    };
    let played = [*b"vp09", *b"vp09", *b"vp08"];
    assert_eq!(kinds(&mut reader, 0), played);
    let restart = reader.tables().restart(0, 0, &|_| true);
    reader.seek_stream(restart.to_byte, Some(0), 0);
    assert_eq!(kinds(&mut reader, restart.to_byte as usize), played);
}

/// A restart among fragments that state no times and a list that leaves a track out. The track
/// starts by the pictures of the fragment it is first in, not by those the restart landed on.
#[test]
fn a_track_first_met_past_a_restart_starts_with_the_pictures_beside_it() {
    let rows = &[[1000, 4, SYNC]];
    let alone = [moof(&[Run { time: None, rows, ..RUN }], 0), mdat(4)].concat();
    let both = [Run { time: None, rows, ..RUN }, Run { track: 2, time: None, at: 4, rows, ..RUN }];
    let both = [moof(&both, 0), mdat(8)].concat();
    let head = head();
    let parts = [&both, &alone, &alone, &alone, &both];
    let mut at = head.len() as u32;
    let mut tfra = be32(&[1, 0, parts.len() as u32]);
    for (n, part) in parts.iter().enumerate() {
        tfra.extend(be32(&[n as u32 * 1000, at]));
        tfra.extend([1, 1, 1]);
        at += part.len() as u32;
    }
    let tables = full(b"tfra", &tfra);
    let mfro = full(b"mfro", &be32(&[tables.len() as u32 + 24]));
    let mfra = boxed(b"mfra", &[tables, mfro].concat());
    let file = [head.clone(), parts.map(Vec::as_slice).concat()].concat();
    let mut reader = Mp4Reader::indexed(&file, &mfra).expect("resolves");
    let from = head.len() + both.len();
    reader.seek_stream(from as u64, Some(1_000_000_000), 1_000_000_000);
    reader.push_bytes(&file[from..]);
    let mut times = [Vec::new(), Vec::new()];
    while let Some(sample) = reader.next_sample() {
        times[sample.track_index].push(sample.dts);
    }
    assert_eq!(times, [vec![1000, 2000, 3000, 4000], vec![4000]]);
}

/// A movie of many small fragments reads in one pass over each.
#[test]
fn many_small_fragments_all_play() {
    let parts: Vec<Vec<u8>> = (0..20_000).map(|n| picture(n * 100)).collect();
    let read = read_in(64 << 10, &head(), &parts);
    assert_eq!((read.rows.len(), read.errors.len()), (20_000, 0));
}

/// What lies ahead of its `moof` is kept up to a bound, the boxes behind it count too.
#[test]
fn an_mdat_without_a_moof_holds_no_more_than_its_bound() {
    let filler = vec![0x5A_u8; 1 << 20];
    let held = |reader: &mut Mp4Reader| {
        let mut most = 0;
        for _ in 0..300 {
            reader.push_bytes(&filler);
            while reader.next_sample().is_some() {}
            most = most.max(reader.held());
        }
        (most, reader.held())
    };
    let long = |kind: &[u8; 4]| [&be32(&[1])[..], kind, &(1u64 << 40).to_be_bytes()].concat();
    for kind in [b"free", b"uuid"] {
        let mut reader = Mp4Reader::new(&head()).expect("the head resolves");
        reader.push_bytes(&[head(), picture(0), mdat(4), long(kind)].concat());
        let (most, last) = held(&mut reader);
        assert!(most <= 258 << 20 && last < 2 << 20, "{most} then {last} octets");
    }
}

/// A picture track over `rows` of `stts`, `sizes` samples of 4 octets in the chunks `places` lists.
fn stored(id: u32, entry: &[u8], rows: &[u32], sizes: u32, places: &[u32]) -> Vec<u8> {
    let handler = if entry[4..8] == *b"sowt" { b"soun" } else { b"vide" };
    let old = trak(id, handler, &[entry.to_vec()], 0);
    let place = |name: &[u8]| old.windows(4).position(|kind| kind == name).expect("a box") - 4;
    let (stbl, stts) = (place(b"stbl"), place(b"stts"));
    let tables = [
        full(b"stts", &be32(rows)),
        full(b"stsz", &be32(&[4, sizes])),
        full(b"stsc", &be32(&[1, 1, sizes, 1])),
        full(b"stco", &be32(places)),
    ];
    let stbl_of = boxed(b"stbl", &[&old[stbl + 8..stts], &tables.concat()].concat());
    let minf = boxed(b"minf", &stbl_of);
    let mdia = boxed(b"mdia", &[&old[place(b"mdia") + 8..place(b"minf")], &minf].concat());
    boxed(b"trak", &[&old[8..place(b"mdia")], &mdia].concat())
}

fn stored_head(traks: &[Vec<u8>]) -> Vec<u8> {
    let trex = |id: u32| full(b"trex", &be32(&[id, 1, 100, 4, 0]));
    let mvhd = full(b"mvhd", &[be32(&[0, 0, 1000, 0]), vec![0u8; 80]].concat());
    let mvex = boxed(b"mvex", &[trex(1), trex(2)].concat());
    let moov = boxed(b"moov", &[mvhd, traks.concat(), mvex].concat());
    [boxed(b"ftyp", b"isom\0\0\0\0isom"), moov].concat()
}

/// A track whose tables do not hold together is left out of the first `moov` and of the same one
/// met again, and the clocks stay those of the tracks that are left.
#[test]
fn fragments_play_beside_a_track_the_moov_lost() {
    let mut entry = vec![0u8; 78];
    entry[7] = 1;
    entry[24..28].copy_from_slice(&[0, 64, 0, 48]);
    let entry = boxed(b"vp09", &entry);
    let lost = stored(1, &entry, &[1, 50, 100], 50, &[0]);
    let kept = stored(2, &entry, &[1, 3, 100], 3, &[1, 28]);
    let head = stored_head(&[lost, kept]);
    let run = Run { track: 2, time: None, rows: &[[100, 4, SYNC]], ..RUN };
    let part = [moof(&[run], 0), mdat(4)].concat();
    let file = [&head[..], &part, &part].concat();
    for from in [0, head.len()] {
        let mut reader = Mp4Reader::new(&file).expect("the head resolves");
        reader.seek_stream(from as u64, Some(0), 0);
        reader.push_bytes(&file[from..]);
        let of_fragments = |sample: &ResolvedSample| sample.dts >= 300;
        let samples = std::iter::from_fn(|| reader.next_sample()).filter(of_fragments);
        assert_eq!(samples.map(|sample| sample.dts).collect::<Vec<_>>(), [300, 400], "from {from}");
        assert_eq!((reader.take_error(), reader.is_lost()), (None, false));
    }
}

/// The frames of PCM count one by one, and samples past the `stts` last as the last it states.
#[test]
fn a_fragment_without_a_time_goes_on_behind_every_frame_and_past_a_short_stts() {
    let mut sound = vec![0u8; 28];
    (sound[7], sound[17], sound[19]) = (1, 2, 16);
    sound[24..26].copy_from_slice(&48_000u16.to_be_bytes());
    let sound = boxed(b"sowt", &sound);
    for rows in [[1, 48_000, 1], [1, 100, 1]] {
        let head = stored_head(&[stored(1, &sound, &rows, 48_000, &[1, 28])]);
        let run = Run { time: None, rows: &[[100, 4, SYNC]], ..RUN };
        let read = read_in(1 << 20, &head, &[moof(&[run], 0), mdat(4)]);
        assert_eq!(read.rows.last().map(|row| row.1), Some(48_000));
    }
}

/// A last sample stated to last too long covers nothing of the next fragment.
#[test]
fn a_last_duration_too_long_hides_no_picture() {
    let rows = &[[33, 4, SYNC], [33, 4, DELTA], [33, 4, DELTA], [500, 4, DELTA]];
    let at = |time: u32| [moof(&[Run { time: Some(time), rows, ..RUN }], 0), mdat(16)].concat();
    let read = read(&[at(0), at(132), at(264)]);
    assert_eq!((read.rows.len(), read.hidden.contains(&true)), (12, false));
}

/// Zeroes say nothing, so the decode times of fragments without a `tfdt` go on behind them.
#[test]
fn decode_times_go_on_behind_zeroes() {
    let one = [moof(&[Run { time: None, rows: &[[100, 4, SYNC]], ..RUN }], 0), mdat(4)].concat();
    let read = read(&[one.clone(), one.clone(), vec![0; 64], one.clone(), one]);
    let times: Vec<i64> = read.rows.iter().map(|row| row.1).collect();
    assert_eq!((times, read.errors), (vec![0, 100, 200, 300], vec![]));
}

/// A last sample of no ticks starts where the next fragment does, which restates none of it.
#[test]
fn a_last_sample_of_no_ticks_hides_nothing_of_the_next_fragment() {
    let rows = &[[100, 4, SYNC], [100, 4, DELTA], [100, 4, DELTA], [0, 4, DELTA]];
    let at = |time: Option<u32>| [moof(&[Run { time, rows, ..RUN }], 0), mdat(16)].concat();
    for (second, third) in [(None, None), (Some(300), Some(600))] {
        let read = read(&[at(Some(0)), at(second), at(third)]);
        let times: Vec<i64> = read.rows.iter().map(|row| row.1).collect();
        assert_eq!(times, [0, 100, 200, 300, 300, 400, 500, 600, 600, 700, 800, 900]);
        assert!(!read.hidden.contains(&true), "{:?}", read.hidden);
    }
}

/// A fragment of track 1 at `time`, the ticks, the octets, the flags and the composition offset of
/// each picture.
fn part(time: u32, rows: &[[u32; 4]]) -> Vec<u8> {
    let made = |data: u32| {
        let rows = [be32(&[0x0F01, rows.len() as u32, data]), be32(rows.as_flattened())];
        let tfhd = boxed(b"tfhd", &be32(&[0x0002_0000, 1]));
        let tfdt = full(b"tfdt", &be32(&[time]));
        let traf = boxed(b"traf", &[tfhd, tfdt, boxed(b"trun", &rows.concat())].concat());
        boxed(b"moof", &[full(b"mfhd", &be32(&[1])), traf].concat())
    };
    [made(made(0).len() as u32 + 8), mdat(rows.len() as u8 * 4)].concat()
}

/// A fragment that states the key of an open group again, ahead of the pictures that lead it. The
/// key was out, those were not and are shown.
#[test]
fn the_pictures_that_lead_a_key_stated_twice_are_shown() {
    let first = part(0, &[[100, 4, SYNC, 0], [100, 4, DELTA, 0], [100, 4, SYNC, 200]]);
    let again = [[100, 4, SYNC, 200], [100, 4, DELTA, 0], [100, 4, DELTA, 0], [100, 4, DELTA, 0]];
    let read = read(&[first, part(200, &again)]);
    assert_eq!(read.hidden, [false, false, false, true, false, false, false]);
    assert_eq!(read.errors, []);
}

/// The `mdat` of a `moof` was never written, by a recorder that lost power. It is said, and the
/// fragments behind that state no time go on behind what the `moof` states (8.8.12).
#[test]
fn a_moof_without_its_mdat_is_said_and_keeps_its_time() {
    let of = |rows: &[[u32; 3]]| moof(&[Run { time: None, rows, ..RUN }], 0);
    let one = [of(&[[100, 4, SYNC]]), mdat(4)].concat();
    let lost = of(&[[100, 4, SYNC], [100, 4, DELTA], [100, 4, DELTA]]);
    for gap in [vec![0; 20], Vec::new()] {
        let read = read(&[one.clone(), lost.clone(), gap, one.clone(), one.clone()]);
        let times: Vec<i64> = read.rows.iter().map(|row| row.1).collect();
        assert_eq!(times, [0, 400, 500]);
        assert_eq!(read.errors, [Mp4Error::Inconsistent("a sample outside its mdat")]);
    }
    let cut = read(&[one, lost]);
    assert_eq!((cut.rows.len(), cut.errors.len()), (1, 1));
    // the first of two came
    let runs = [[100, 4, SYNC]; 2];
    let half = [
        Run { time: None, rows: &runs[..1], ..RUN },
        Run { time: None, at: 12, rows: &runs, ..RUN },
    ];
    let one = [of(&[[100, 4, SYNC]]), mdat(4)].concat();
    for behind in [vec![0; 20], mdat(0)] {
        let read = read(&[one.clone(), moof(&half, 0), mdat(4), behind, one.clone()]);
        let times: Vec<i64> = read.rows.iter().map(|row| row.1).collect();
        assert_eq!((times, read.errors.len()), (vec![0, 100, 400], 1));
    }
    // one that states no samples lacks none
    let empty = read(&[picture(0), of(&[]), vec![0; 20], picture(500)]);
    assert_eq!((empty.rows.len(), empty.errors.len()), (2, 0));
}

fn vp09(width: u8) -> Vec<u8> {
    let mut entry = vec![0u8; 78];
    entry[7] = 1;
    entry[24..28].copy_from_slice(&[0, width, 0, 48]);
    boxed(b"vp09", &entry)
}

/// Another `moov` in the middle of a file, of the same lost track and another picture size. The
/// fragments behind it that state no time go on behind the samples of the track that is left.
#[test]
fn another_moov_leaves_the_lost_track_out_of_its_clocks() {
    let of = |width: u8, held: u32| {
        let lost = stored(1, &vp09(width), &[1, 50, 100], 50, &[0]);
        stored_head(&[lost, stored(2, &vp09(width), &[1, held, 100], held, &[1, 28])])
    };
    let run = Run { track: 2, time: None, rows: &[[100, 4, SYNC]], ..RUN };
    let part = [moof(&[run], 0), mdat(4)].concat();
    let parts = [part.clone(), of(128, 4), part.clone(), part];
    let read = read_behind(&of(64, 3), &parts);
    let times: Vec<i64> = read.rows.iter().map(|row| row.1).collect();
    assert_eq!(times, [300, 400, 500]);
    assert_eq!((read.widths, read.errors), (vec![64, 128, 128], vec![]));
}

/// An `mdat` nothing names is kept for a `moof` behind it, and let go where one with samples of
/// the `moov` comes first.
#[test]
fn an_mdat_of_the_moov_lets_go_of_the_one_kept_before_it() {
    const HELD: u32 = 1 << 20;
    let of = |at: u32| stored_head(&[stored(1, &vp09(64), &[1, HELD, 1], HELD, &[1, at])]);
    let head = of(0).len() as u32;
    let head = of(head + 12 + 8);
    let data = boxed(b"mdat", &vec![0x5A; 4 * HELD as usize]);
    let mut reader = Mp4Reader::new(&head).expect("the head resolves");
    reader.push_bytes(&[head, mdat(4)].concat());
    let (mut out, mut most) = (0, 0);
    for piece in data.chunks(64 << 10) {
        reader.push_bytes(piece);
        out += std::iter::from_fn(|| reader.next_sample()).count();
        most = most.max(reader.held());
    }
    assert_eq!(out, HELD as usize);
    assert!(most <= 256 << 10, "{most} octets");
}

/// Damage hides how long what it took lasted, so the time of a fragment behind it that states none
/// is what the `mfra` lists it at.
#[test]
fn a_fragment_behind_damage_starts_when_it_is_listed() {
    let one = [moof(&[Run { time: None, rows: &[[100, 4, SYNC]], ..RUN }], 0), mdat(4)].concat();
    let junk = [be32(&[4]), vec![0x5A; one.len() - 4]].concat();
    let parts = [&one, &one, &junk, &junk, &one, &one];
    let head = head();
    let mut tfra = be32(&[1, 0, parts.len() as u32]);
    for n in 0..parts.len() as u32 {
        tfra.extend(be32(&[n * 100, head.len() as u32 + n * one.len() as u32]));
        tfra.extend([1, 1, 1]);
    }
    let tables = full(b"tfra", &tfra);
    let mfro = full(b"mfro", &be32(&[tables.len() as u32 + 24]));
    let mfra = boxed(b"mfra", &[tables, mfro].concat());
    let file = [head, parts.map(Vec::as_slice).concat()].concat();
    let mut reader = Mp4Reader::indexed(&file, &mfra).expect("resolves");
    reader.push_bytes(&file);
    let times: Vec<i64> =
        std::iter::from_fn(|| reader.next_sample()).map(|sample| sample.dts).collect();
    assert_eq!(times, [0, 100, 400, 500]);
}

/// A fragment that stores a track backwards goes out as decoded. One track that restarts while it
/// does makes no other repeat what is out, though that lies behind what is left.
#[test]
fn a_track_that_restarts_in_a_fragment_stored_backwards_repeats_none_of_another() {
    let one = |track: u32, n: u32, at: i32| {
        let rows: &[[u32; 3]] = if n == 0 { &[[100, 4, SYNC]] } else { &[[100, 4, DELTA]] };
        (track, n * 100, at, rows)
    };
    let of = |from: u32| {
        let backward = (0..4).map(|n| one(1, n, 12 - 4 * n as i32));
        let runs: Vec<Run<'_>> = backward
            .chain((0..4).map(|n| one(2, n, 16 + 4 * n as i32)))
            .map(|(track, time, at, rows)| Run { track, time: Some(from + time), at, rows, ..RUN })
            .collect();
        [moof(&runs, 0), mdat(32)].concat()
    };
    let head = head();
    let file = [&head[..], &of(0), &of(400)].concat();
    let whole: Vec<i64> = (0..8).map(|n| n * 100).collect();
    for taken in 1..16 {
        let mut reader = Mp4Reader::new(&file).expect("the head resolves");
        reader.push_bytes(&file);
        let mut times = [Vec::new(), Vec::new()];
        for _ in 0..taken {
            let sample = reader.next_sample().expect("a sample");
            times[sample.track_index].push(sample.dts);
        }
        times[1].clear();
        reader.select(1, false);
        reader.rejoin(1, head.len() as u64, 0);
        reader.push_bytes(&file[head.len()..]);
        while let Some(sample) = reader.next_sample() {
            times[sample.track_index].push(sample.dts);
        }
        assert_eq!(times, [whole.clone(), whole.clone()], "behind {taken}");
    }
}

/// An edit starts inside the first picture of the second fragment. Those before it are stamped
/// where it starts, which makes no overlap of fragments that decode one behind the other.
#[test]
fn an_edit_that_moves_stamps_makes_no_overlap() {
    let edit = full(b"elst", &be32(&[1, 0, 450, 1 << 16]));
    let old = trak(1, b"vide", &[vp09(64)], 0);
    let (tkhd, mdia) = old[8..].split_at(8 + 4 + 80);
    let head = stored_head(&[boxed(b"trak", &[tkhd, &boxed(b"edts", &edit), mdia].concat())]);
    let first = part(0, &[[100, 4, SYNC, 200], [100, 4, DELTA, 0], [100, 4, DELTA, 100]]);
    let behind = part(300, &[[100, 4, SYNC, 100], [100, 4, DELTA, 100], [100, 4, DELTA, 100]]);
    let read = read_behind(&head, &[first, behind]);
    assert_eq!(read.hidden, [true, true, true, false, false, false]);
    assert_eq!(read.errors, []);
}
