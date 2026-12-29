//! Sample tables that disagree or are damaged. A track plays what its tables still say, and one
//! that says nothing leaves the others.

#![cfg(feature = "mp4_demux")]
// Test code builds its inputs on the heap.
#![allow(clippy::disallowed_methods)]

use profluens_containers::mp4::reader::Limits;
use profluens_containers::mp4::{Mp4Error, Mp4Reader};

static TINY_AV: &[u8] = include_bytes!("fixtures/mp4/tiny_av.mp4");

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
    values.iter().flat_map(|value| value.to_be_bytes()).collect()
}

/// The tables of a track, six samples of 1 to 6 octets in chunks of two when they are whole.
struct Tables<'a> {
    stts: &'a [u32],
    stsz: &'a [u32],
    stsc: &'a [u32],
    stco: &'a [u32],
}

const TIMES: &[u32] = &[1, 6, 10];
const SIZES: &[u32] = &[0, 6, 1, 2, 3, 4, 5, 6];
const CHUNKS: &[u32] = &[1, 1, 2, 1];
const PLACES: &[u32] = &[3, 100, 200, 300];
const WHOLE: Tables<'static> = Tables { stts: TIMES, stsz: SIZES, stsc: CHUNKS, stco: PLACES };

fn trak(tables: &Tables<'_>, tail: &[u8]) -> Vec<u8> {
    let stbl = [
        full(b"stsd", &[be32(&[1]), boxed(b"raw ", &[0u8; 8])].concat()),
        full(b"stts", &be32(tables.stts)),
        full(b"stsz", &be32(tables.stsz)),
        full(b"stsc", &be32(tables.stsc)),
        full(b"stco", &be32(tables.stco)),
    ]
    .concat();
    let mdhd = full(b"mdhd", &be32(&[0, 0, 1000, 0, 0]));
    let mdia = boxed(b"mdia", &[mdhd, boxed(b"minf", &boxed(b"stbl", &stbl))].concat());
    boxed(b"trak", &[&mdia[..], tail].concat())
}

fn movie(traks: &[Vec<u8>]) -> Vec<u8> {
    boxed(b"moov", &traks.concat())
}

/// Each sample's place, size and decode time.
fn samples(head: &[u8]) -> Result<Vec<(u64, u32, i64)>, Mp4Error> {
    let reader = Mp4Reader::new(head)?;
    Ok(reader.samples().map(|sample| (sample.offset(), sample.size(), sample.dts())).collect())
}

#[test]
fn tables_that_disagree_give_the_samples_all_of_them_hold() {
    let whole = [(100, 1, 0), (101, 2, 10), (200, 3, 20), (203, 4, 30), (300, 5, 40), (305, 6, 50)];
    let cases = [
        ("whole", WHOLE, 6),
        ("times for four", Tables { stts: &[1, 4, 10], ..WHOLE }, 6),
        ("times for nine", Tables { stts: &[1, 9, 10], ..WHOLE }, 6),
        ("sizes of five", Tables { stsz: &[0, 5, 1, 2, 3, 4, 5], ..WHOLE }, 5),
        ("sizes of three", Tables { stsz: &[0, 3, 1, 2, 3], ..WHOLE }, 3),
        ("two chunks", Tables { stco: &[2, 100, 200], ..WHOLE }, 4),
        ("a run past the chunks", Tables { stsc: &[3, 1, 2, 1, 4, 9, 1, 7, 1, 1], ..WHOLE }, 6),
    ];
    for (name, tables, count) in cases {
        let got = samples(&movie(&[trak(&tables, &[])]));
        assert_eq!(got.as_deref(), Ok(&whole[..count]), "{name}");
    }
    for (name, tables) in [
        ("no time", Tables { stts: &[0], ..WHOLE }),
        ("no chunk", Tables { stco: &[0], ..WHOLE }),
        ("no run", Tables { stsc: &[0], ..WHOLE }),
        ("runs that fall", Tables { stsc: &[2, 1, 2, 1, 1, 2, 1], ..WHOLE }),
    ] {
        assert!(samples(&movie(&[trak(&tables, &[])])).is_err(), "{name}");
    }
}

/// The one that states more samples than are taken is left out too.
#[test]
fn a_track_whose_tables_do_not_hold_leaves_the_others() {
    let bad = Tables { stts: &[0], ..WHOLE };
    let huge = Tables {
        stts: &[1, 0xFFFF_FFFF, 1],
        stsz: &[1, 0xFFFF_FFFF],
        stsc: &[1, 1, 0xFFFF_FFFF, 1],
        stco: &[1, 0],
    };
    let far = Tables { stco: &[3, 400, 500, 600], ..WHOLE };
    let head = movie(&[&bad, &WHOLE, &huge, &far].map(|tables| trak(tables, &[])));
    let reader = Mp4Reader::new(&head).expect("two tracks");
    let ids: Vec<u32> = reader.tracks().iter().map(|track| track.track_id).collect();
    assert_eq!(ids, [2, 4]);
    let placed: Vec<(usize, u64)> =
        reader.samples().map(|sample| (sample.track(), sample.offset())).collect();
    assert_eq!(placed.len(), 12);
    assert_eq!((placed[0], placed[6]), ((0, 100), (1, 400)));
    let tables = reader.tables();
    assert_eq!(tables.skipped_tracks(), 2);
    let told = tables.track_skipped().expect("told").to_string();
    assert!(told.contains("stts"), "the first left out is told of, {told}");

    // the budget is spent on the tracks that play, whatever the others state
    for (samples, count) in [(12, 2), (11, 1)] {
        let limits = Limits { samples, ..Limits::default() };
        let reader = Mp4Reader::bounded(&head, &[], limits).expect("the budget holds one");
        assert_eq!(reader.tracks().len(), count, "{samples}");
    }
}

/// Each of 200 tracks states millions of samples and lays them over one another five times, more
/// than a file octet is given out, told at the last of them.
#[test]
fn tracks_that_break_late_cost_what_their_boxes_do() {
    const FIFTH: u32 = 3_300_000;
    let hostile = Tables {
        stts: &[1, 5 * FIFTH, 1],
        stsz: &[1, 5 * FIFTH],
        stsc: &[1, 1, FIFTH, 1],
        stco: &[5, 0, 0, 0, 0, 0],
    };
    let mut traks = vec![trak(&hostile, &[]); 200];
    traks.push(trak(&WHOLE, &[]));
    let limits = Limits { file_len: Some(u64::from(FIFTH)), ..Limits::default() };
    let begin = std::time::Instant::now();
    let reader = Mp4Reader::bounded(&movie(&traks), &[], limits).expect("one plays");
    let took = begin.elapsed();
    assert_eq!((reader.tracks().len(), reader.samples().len()), (1, 6));
    assert!(took.as_secs() < 5, "{took:?}");
}

#[test]
fn a_malformed_box_behind_what_a_track_needs_leaves_it() {
    let torn = [0, 0, 0, 3, b'j', b'u', b'n', b'k'];
    let good = trak(&WHOLE, &[]);
    for (name, head) in [
        ("in the trak", movie(&[trak(&WHOLE, &torn)])),
        ("in the moov", movie(&[good.clone(), torn.to_vec()])),
        ("in the udta", movie(&[trak(&WHOLE, &boxed(b"udta", &torn))])),
    ] {
        assert_eq!(samples(&head).map(|got| got.len()), Ok(6), "{name}");
    }
    assert!(Mp4Reader::new(&movie(&[torn.to_vec(), good])).is_err(), "nothing ahead of it");
}

/// FFmpeg reads as many entries as there are, an `elst` may state more than its box holds.
#[test]
fn an_edit_list_that_states_too_many_entries_keeps_those_it_holds() {
    let elst = |stated: u32| {
        let edts = boxed(b"edts", &full(b"elst", &be32(&[stated, 0, 20, 0x1_0000])));
        samples(&movie(&[trak(&WHOLE, &edts)]))
    };
    assert_eq!(elst(1).map(|got| got.len()), Ok(4));
    assert_eq!(elst(7), elst(1));
}

#[test]
fn a_track_that_states_no_timescale_runs_by_that_of_the_movie() {
    let mut head = movie(&[trak(&WHOLE, &[])]);
    let mdhd = head.windows(4).position(|kind| kind == b"mdhd").expect("an mdhd");
    head[mdhd + 16..mdhd + 20].fill(0);
    let mvhd = full(b"mvhd", &be32(&[0, 0, 600, 0]));
    let timed = boxed(b"moov", &[&mvhd[..], &head[8..]].concat());
    for (scale, head) in [(1, &head), (600, &timed)] {
        assert_eq!(Mp4Reader::new(head).expect("resolves").tracks()[0].timescale, scale);
    }
}

/// Pictures without a sync sample play on after a seek and after they are selected again.
#[test]
fn a_video_track_without_a_sync_sample_is_not_shut_by_a_seek() {
    let mut head = TINY_AV.to_vec();
    let stss = head.windows(4).position(|kind| kind == b"stss").expect("an stss");
    head[stss + 8..stss + 12].fill(0);
    let mut reader = Mp4Reader::new(&head).expect("resolves");
    let video = reader.tracks().iter().position(|track| track.width > 0).expect("video");
    let left = |reader: &mut Mp4Reader| {
        std::iter::from_fn(|| reader.next_wanted()).filter(|(_, s)| s.track() == video).count()
    };
    let every = reader.samples().filter(|sample| sample.track() == video).count();
    reader.select(video, false);
    reader.select(video, true);
    assert_eq!(left(&mut reader), every, "selected again");
    reader.seek_stream(0, Some(0), 0);
    assert_eq!(left(&mut reader), every, "a seek to the start");
    let point = reader.tracks()[video].duration_ns / 2;
    reader.seek_stream(0, Some(point), point);
    let rest = left(&mut reader);
    assert!((1..every).contains(&rest), "{rest} of {every} from the middle");
}

/// A sync table behind a damaged box is not told from none, the pictures play and none is
/// called a key.
#[test]
fn a_damaged_sync_table_makes_no_picture_a_key() {
    let place = |file: &[u8], kind: &[u8; 4]| {
        file.windows(4).position(|name| name == kind).expect("the box") - 4
    };
    let mut head = TINY_AV.to_vec();
    let (stss, stsc, stco) = (place(&head, b"stss"), place(&head, b"stsc"), place(&head, b"stco"));
    let len = u32::from_be_bytes([head[stco], head[stco + 1], head[stco + 2], head[stco + 3]]);
    head[stss..stco + len as usize].rotate_left(stsc - stss);
    let pictures = |head: &[u8]| {
        let reader = Mp4Reader::new(head).expect("resolves");
        let video = reader.tracks().iter().position(|track| track.width > 0).expect("video");
        let of_video = || reader.samples().filter(|sample| sample.track() == video);
        (of_video().count(), of_video().filter(|sample| sample.sync()).count())
    };
    let (every, keys) = pictures(&head);
    let whole = head.clone();
    assert!(keys > 0 && keys < every);
    let stss = place(&head, b"stss");
    for torn in [3u32, 0x7000_0000] {
        head[stss..stss + 4].copy_from_slice(&torn.to_be_bytes());
        assert_eq!(pictures(&head), (every, 0), "a size of {torn}");
    }
    // a tail that names no sync table hides none, every picture is a key (8.6.2)
    let len = u32::from_be_bytes([whole[stss], whole[stss + 1], whole[stss + 2], whole[stss + 3]]);
    for fill in [0xFF, 0x01] {
        head[stss..stss + len as usize].fill(fill);
        assert_eq!(pictures(&head), (every, every), "a tail of {fill}");
    }
}

/// A delta below zero takes back ticks of those behind it. A fragment without a `tfdt` goes on
/// where the last sample of the `moov` ends on that clock.
#[test]
fn a_fragment_goes_on_behind_a_moov_with_a_negative_delta() {
    let back = 900u32.wrapping_neg();
    for (stts, end) in [
        // one tick is left that four samples do not share
        (&[3, 1, 1000, 1, back, 4, 1000][..], 1000 - 900 + 4000 + 1),
        (&[1, 6, 10], 60),
        // the last one goes on
        (&[2, 1, 1000, 1, 10], 1050),
    ] {
        let trex = full(b"trex", &be32(&[1, 1, 10, 4, 0]));
        let moov = [trak(&Tables { stts, ..WHOLE }, &[]), boxed(b"mvex", &trex)];
        let tfhd = boxed(b"tfhd", &be32(&[0x0002_0000, 1]));
        let moof = |data: u32| {
            let trun = boxed(b"trun", &be32(&[1, 1, data]));
            let traf = boxed(b"traf", &[&tfhd[..], &trun].concat());
            boxed(b"moof", &[full(b"mfhd", &be32(&[1])), traf].concat())
        };
        let moof = moof(moof(0).len() as u32 + 8);
        let file = [movie(&moov), moof, boxed(b"mdat", &[0; 4])].concat();
        let mut reader = Mp4Reader::new(&file).expect("resolves");
        let own: Vec<i64> = reader.samples().map(|sample| sample.dts()).collect();
        assert!(own.is_sorted() && own[5] < end, "{own:?}");
        reader.push_bytes(&file);
        let last = std::iter::from_fn(|| reader.next_sample()).last().expect("samples");
        assert_eq!((last.dts, reader.take_error()), (end, None), "{stts:?}");
    }
}

/// A file cut in its `moov` or in a box of it plays the tracks ahead of the cut, whole.
#[test]
fn a_moov_cut_short_costs_what_lies_behind_the_cut() {
    let far = Tables { stco: &[3, 400, 500, 600], ..WHOLE };
    let (one, other) = (trak(&WHOLE, &[]), trak(&far, &[]));
    let mut head = movie(&[one.clone(), other.clone(), boxed(b"udta", &[0; 40])]);
    let ends = [8 + one.len(), 8 + one.len() + other.len()];
    for len in 0..=head.len() {
        let tracks = Mp4Reader::new(&head[..len]).map_or(0, |reader| reader.tracks().len());
        let whole = ends.iter().filter(|end| **end <= len).count();
        // its tables lie last, a trak that lacks padding behind them alone has all of them
        assert_eq!(tracks, whole, "cut at {len}");
    }
    // the last box in it runs on past it
    let udta = ends[1];
    head[udta..udta + 4].copy_from_slice(&4096u32.to_be_bytes());
    let reader = Mp4Reader::new(&head).expect("two tracks");
    assert_eq!(reader.samples().len(), 12);
    assert_eq!(reader.tables().track_skipped(), None, "no track is lost with it");
}

/// Media a track shows again plays once, where the lower chunk has it.
#[test]
fn a_chunk_over_the_octets_of_another_costs_that_chunk() {
    let first = [(100, 1, 0), (101, 2, 10)];
    let last = [(300, 5, 40), (305, 6, 50)];
    let middle = [(200, 3, 20), (203, 4, 30)];
    for (name, places, want) in [
        ("the same", &[3, 100, 100, 300], [first, last].concat()),
        ("over its end", &[3, 100, 102, 300], [first, last].concat()),
        ("behind it", &[3, 100, 103, 300], {
            [first, [(103, 3, 20), (106, 4, 30)], last].concat()
        }),
        ("the first two within the third", &[3, 300, 200, 305], {
            [middle, [(300, 1, 0), (301, 2, 10)], [(305, 5, 40), (310, 6, 50)]].concat()
        }),
        ("a lower one behind", &[3, 205, 200, 300], {
            [[(205, 1, 0), (206, 2, 10)], last].concat()
        }),
    ] {
        let tables = Tables { stco: places, ..WHOLE };
        assert_eq!(samples(&movie(&[trak(&tables, &[])])), Ok(want), "{name}");
    }
}

/// A sample whose size runs over the chunks behind it is wrong, not each of those.
#[test]
fn a_size_over_the_chunks_behind_costs_that_sample() {
    let first = [(100, 1, 0), (101, 2, 10)];
    let last = [(300, 5, 40), (305, 6, 50)];
    for (sizes, want) in [
        (&[0, 6, 1, 2, 3, 400, 5, 6], [&first[..], &[(200, 3, 20)], &last].concat()),
        (&[0, 6, 400, 2, 3, 4, 5, 6], [&[(200, 3, 20), (203, 4, 30)][..], &last].concat()),
        // over one chunk and into the next
        (&[0, 6, 1, 202, 3, 4, 5, 6], [&first[..1], &[(200, 3, 20), (203, 4, 30)], &last].concat()),
    ] {
        let tables = Tables { stsz: sizes, ..WHOLE };
        assert_eq!(samples(&movie(&[trak(&tables, &[])])), Ok(want), "{sizes:?}");
    }
    // two that start where one of a lower number does are not run over
    let tables = Tables {
        stsz: &[0, 3, 10, 4, 5],
        stsc: &[2, 1, 1, 1, 2, 2, 1],
        stco: &[2, 100, 100],
        ..WHOLE
    };
    assert_eq!(samples(&movie(&[trak(&tables, &[])])), Ok(vec![(100, 10, 0)]));
}

/// Offsets that fall back, as those past 4 GB do in 32 bits, are wrong and not the sizes of what
/// they point into. The chunks that lead back are left out, however many samples they hold.
#[test]
fn chunks_that_lead_back_into_a_sample_leave_it_whole() {
    let one_each = |sizes: &[u32], places: &[u32]| {
        let count = sizes.len() as u32;
        let (stts, stsz) = ([1, count, 10], [&[0, count][..], sizes].concat());
        let stco = [&[count][..], places].concat();
        let tables = Tables { stts: &stts, stsz: &stsz, stsc: &[1, 1, 1, 1], stco: &stco };
        let samples = samples(&movie(&[trak(&tables, &[])])).expect("resolves");
        samples.into_iter().map(|sample| sample.0).collect::<Vec<_>>()
    };
    let back = one_each(&[900, 50, 50, 9, 9, 9], &[100, 1000, 1050, 200, 300, 1100]);
    assert_eq!(back, [100, 1000, 1050, 1100]);
    // the same places in turn are run over by the first
    let over = one_each(&[900, 9, 9, 50, 50], &[100, 200, 300, 1000, 1050]);
    assert_eq!(over, [200, 300, 1000, 1050]);
    // as many as it costs do not say so, beside a size that is wrong
    let even = one_each(&[900, 50, 50, 900, 9, 9], &[100, 200, 1000, 2000, 2100, 2200]);
    assert_eq!(even, [100, 1000, 2100, 2200]);
    // two that share octets are one of them
    let shared = one_each(&[900, 50, 50, 50], &[100, 200, 220, 1000]);
    assert_eq!(shared, [100, 1000]);
    // nor where the last of them runs over more than was saved
    let more = Tables {
        stts: &[1, 8, 10],
        stsz: &[0, 8, 300, 20, 300, 10, 10, 10, 10, 10],
        stsc: &[2, 1, 1, 1, 4, 5, 1],
        stco: &[4, 100, 150, 200, 450],
    };
    let kept: Vec<u64> =
        samples(&movie(&[trak(&more, &[])])).unwrap().iter().map(|sample| sample.0).collect();
    assert_eq!(kept, [100, 450, 460, 470, 480, 490]);
}

/// Tracks over the same media each put it out, pushed and read at its place, up to four of them.
#[test]
fn tracks_may_share_media() {
    let shifted = Tables { stco: &[3, 101, 200, 304], ..WHOLE };
    let file: Vec<u8> = (0..400).map(|at| at as u8).collect();
    let far = Tables { stco: &[3, 330, 340, 360], ..WHOLE };
    for (tables, tracks) in [
        (vec![&WHOLE, &WHOLE], 2),
        (vec![&WHOLE, &shifted], 2),
        (vec![&WHOLE, &WHOLE, &shifted, &WHOLE], 4),
        (vec![&WHOLE, &WHOLE, &WHOLE, &WHOLE, &WHOLE, &WHOLE, &far], 5),
    ] {
        let head = movie(&tables.iter().map(|one| trak(one, &[])).collect::<Vec<_>>());
        let known = Limits { file_len: Some(file.len() as u64), ..Limits::default() };
        for limits in [known, Limits::default()] {
            let mut reader = Mp4Reader::bounded(&head, &[], limits).expect("resolves");
            assert_eq!(reader.tracks().len(), tracks, "{} tracks", tables.len());
            let placed: Vec<(usize, u64)> =
                reader.samples().map(|sample| (sample.track(), sample.offset())).collect();
            assert_eq!(placed.len(), 6 * tracks);
            let mut got = Vec::new();
            for chunk in file.chunks(7) {
                reader.push_bytes(chunk);
                while let Some(sample) = reader.next_sample() {
                    let data = sample.payload.data();
                    got.push((sample.track_index, u64::from(data[0]), data.len()));
                }
            }
            assert_eq!(got.len(), placed.len());
            for (sample, (track, offset)) in got.iter().zip(&placed) {
                assert_eq!((sample.0, sample.1), (*track, offset % 256));
            }
        }
    }
}

/// A track whose media an alias puts in another file has none of its octets here.
#[test]
fn a_track_of_another_file_is_left_out() {
    let of = |kind: &[u8; 4], flags: u32, len: usize| {
        let whole = trak(&WHOLE, &[]);
        let dref = boxed(kind, &[&be32(&[flags])[..], &vec![0; len]].concat());
        let dinf = boxed(b"dinf", &full(b"dref", &[&be32(&[1])[..], &dref].concat()));
        let entry = whole.windows(4).position(|kind| kind == b"raw ").expect("an entry");
        let minf = whole.windows(4).position(|kind| kind == b"minf").expect("a minf") - 4;
        // the entry names the first reference, all three boxes around the new one grow
        let mut out = [&whole[..minf + 8], &dinf, &whole[minf + 8..]].concat();
        out[entry + dinf.len() + 11] = 1;
        for at in [0, 8, minf] {
            let size = u32::from_be_bytes(out[at..at + 4].try_into().unwrap());
            out[at..at + 4].copy_from_slice(&(size + dinf.len() as u32).to_be_bytes());
        }
        out
    };
    for (kind, flags, len) in [(b"alis", 1, 200), (b"alis", 0, 0), (b"url ", 0, 200)] {
        assert_eq!(samples(&movie(&[of(kind, flags, len)])).map(|got| got.len()), Ok(6));
    }
    let away = of(b"alis", 0, 200);
    let error = samples(&movie(std::slice::from_ref(&away))).expect_err("nothing here");
    assert_eq!(error, Mp4Error::Unsupported("media in another file"));
    assert_eq!(samples(&movie(&[away, trak(&WHOLE, &[])])).map(|got| got.len()), Ok(6));
}

/// A movie that cannot be read says why.
#[test]
fn a_broken_compressed_moov_and_a_reference_movie_are_named() {
    for (kind, told) in [(b"cmov", "dcom"), (b"rmra", "reference movie")] {
        let error = Mp4Reader::new(&movie(&[boxed(kind, &[0; 20])])).err().expect("refused");
        assert!(error.to_string().contains(told), "{error}");
        // beside a track that plays it is nothing
        let head = movie(&[boxed(kind, &[0; 20]), trak(&WHOLE, &[])]);
        assert_eq!(samples(&head).map(|got| got.len()), Ok(6));
    }
}
