use super::*;
use profluens_codec_parsers::bits::BitWriter;

const STEP: u64 = 40;

/// A VOL of vop_time_increment_resolution 25, five bits of time increment.
fn vol() -> Vec<u8> {
    let mut w = BitWriter::new();
    w.flag(false);
    w.u(1, 8);
    w.flag(false);
    w.u(1, 4);
    w.flag(false);
    w.u(0, 2);
    w.flag(true);
    w.u(25, 16);
    w.flag(true);
    w.flag(false);
    w.u(0, 7);
    let mut out = vec![0, 0, 1, 0x20];
    out.extend_from_slice(w.as_bytes());
    out
}

/// A VOP of coding type `t` (0 I, 1 P, 2 B), coded or an N-VOP, its body `extra` bytes.
fn vop(t: u32, coded: bool, extra: usize) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.u(t, 2);
    w.flag(false);
    w.flag(true);
    w.u(3, 5);
    w.flag(true);
    w.flag(coded);
    w.u(0x7F, 7);
    let mut out = vec![0, 0, 1, 0xB6];
    out.extend_from_slice(w.as_bytes());
    out.resize(out.len() + extra, 0x55);
    out
}

fn packed(a: u32, b: u32) -> Vec<u8> {
    [vop(a, true, 8), vop(b, true, 4)].concat()
}

/// The chunks at their times through a retimer, each unit's stamp in decode order with the
/// acts the chunks gave, units out as they are stamped.
fn run(head: &[u8], chunks: &[(Vec<u8>, u64)]) -> (Vec<u64>, Vec<Act>) {
    let mut r = Retime::new(Order::Vop, STEP, head);
    let (mut stamps, mut all, mut acts) = (Vec::new(), Vec::new(), Vec::new());
    for (c, at) in chunks {
        acts.clear();
        r.chunk(c, *at, &mut acts);
        all.extend_from_slice(&acts);
        stamps.extend(std::iter::from_fn(|| r.take()));
    }
    acts.clear();
    r.finish(&mut acts);
    all.extend_from_slice(&acts);
    stamps.extend(std::iter::from_fn(|| r.take()));
    assert_eq!(r.held(), 0);
    (stamps, all)
}

#[test]
fn the_vol_sizes_the_time_increment() {
    assert_eq!(vol_time_bits(&vol(), 0), Some(5));
}

/// B-VOPs stored in decode order show before the I or P they follow, each picture taking the
/// k-th chunk time.
#[test]
fn b_vops_take_the_times_of_the_pictures_they_show_between() {
    let kinds = [0, 1, 2, 2, 1, 2, 2, 0, 2, 2];
    let chunks: Vec<_> =
        kinds.iter().enumerate().map(|(i, &t)| (vop(t, true, 6), i as u64 * STEP)).collect();
    let (stamps, acts) = run(&vol(), &chunks);
    let want: Vec<u64> = [0, 3, 1, 2, 6, 4, 5, 9, 7, 8].iter().map(|k| k * STEP).collect();
    assert_eq!(stamps, want);
    assert!(acts.iter().all(|a| matches!(a, Act::Unit { .. })));
    assert_eq!(acts[0], Act::Unit { from: 0, to: chunks[0].0.len() });
    assert_eq!(acts[1], Act::Unit { from: 0, to: chunks[1].0.len() });
}

/// A stream without B-VOPs keeps its chunk times.
#[test]
fn a_stream_of_i_and_p_vops_keeps_its_times() {
    let chunks: Vec<_> =
        (0..6).map(|i| (vop(if i == 0 { 0 } else { 1 }, true, 6), i * STEP)).collect();
    let (stamps, _) = run(&vol(), &chunks);
    assert_eq!(stamps, (0..6).map(|i| i * STEP).collect::<Vec<_>>());
}

/// XviD's packed stream, a P and a B in one chunk, the B-VOPs a chunk late, an N-VOP where the
/// P shows. Unpacked, each picture shows at the chunk time VfW showed it at.
#[test]
fn packed_b_vops_are_unpacked_and_shown_where_their_chunks_stood() {
    let t = |k: u64| k * STEP;
    let chunks = vec![
        ([vol(), vop(0, true, 20)].concat(), t(0)),
        (packed(1, 2), t(3)),
        (vop(2, true, 3), t(4)),
        (vop(1, false, 0), t(5)),
        (packed(1, 2), t(6)),
        (vop(2, true, 3), t(7)),
        (vop(1, false, 0), t(8)),
    ];
    let (stamps, acts) = run(&[], &chunks);
    // I0, P3, B1, B2, P6, B4, B5 in decode order
    assert_eq!(stamps, [0, 5, 3, 4, 8, 6, 7].map(t));
    let p = vop(1, true, 8).len();
    assert_eq!(
        &acts[..5],
        [
            Act::Unit { from: 0, to: chunks[0].0.len() },
            Act::Unit { from: 0, to: p },
            Act::Stash { from: p, to: chunks[1].0.len() },
            Act::Unstash,
            Act::Stash { from: 0, to: chunks[2].0.len() },
        ]
    );
    assert_eq!(acts[5], Act::Unstash, "the N-VOP gives way to the B-VOP");
    assert_eq!(acts.len(), 11);
}

/// DivX holds the packed B-VOP's place with a stuffing byte, a stash with no chunk after it
/// goes at the end, and one whose placeholder never came is dropped.
#[test]
fn placeholders_without_a_vop_hold_a_place_and_a_stash_left_goes() {
    let t = |k: u64| k * STEP;
    let chunks = vec![
        ([vol(), vop(0, true, 20)].concat(), t(0)),
        (packed(1, 2), t(1)),
        (vec![0x7F], t(2)),
        (packed(1, 2), t(3)),
        (packed(1, 2), t(4)),
    ];
    let (stamps, acts) = run(&[], &chunks);
    assert!(acts.contains(&Act::Drop), "{acts:?}");
    // I, P, B, P (its B dropped), P, B in decode order, the last B at the end
    assert_eq!(stamps.len(), 6);
    assert_eq!(&stamps[..3], [0, 2, 1].map(t));
    assert_eq!(acts.last(), Some(&Act::Unstash));
}

/// Without a VOL an N-VOP is told by its size, a repeat of the last picture is dropped.
#[test]
fn an_n_vop_outside_a_packed_stream_is_dropped() {
    let chunks = vec![(vop(0, true, 20), 0), (vop(1, false, 0), STEP), (vop(1, true, 9), 2 * STEP)];
    let (stamps, acts) = run(&[], &chunks);
    assert_eq!(stamps, [0, 2 * STEP]);
    assert_eq!(acts.len(), 2);
}

/// A seek forgets what waits, the next run's units are stamped from its chunks alone.
#[test]
fn a_reset_forgets_the_run_before() {
    let mut r = Retime::new(Order::Vop, STEP, &vol());
    let mut acts = Vec::new();
    r.chunk(&vop(0, true, 6), 0, &mut acts);
    r.chunk(&vop(1, true, 6), STEP, &mut acts);
    assert_eq!(r.take(), Some(0));
    assert_eq!(r.held(), 1);
    r.reset();
    assert_eq!(r.held(), 0);
    r.chunk(&vop(0, true, 6), 10 * STEP, &mut acts);
    r.finish(&mut acts);
    assert_eq!(r.take(), Some(10 * STEP));
}

/// The video chunks of an AVI, in file order.
fn chunks_of(path: &str) -> Vec<Vec<u8>> {
    let d = std::fs::read(path).unwrap();
    let mut at = d.windows(4).position(|w| w == b"movi").unwrap() + 4;
    let mut out = Vec::new();
    while at + 8 <= d.len() {
        let id = &d[at..at + 4];
        let n = u32::from_le_bytes([d[at + 4], d[at + 5], d[at + 6], d[at + 7]]) as usize;
        if id == b"idx1" || id == b"LIST" {
            break;
        }
        if &id[2..] == b"dc" && n > 0 {
            out.push(d[at + 8..at + 8 + n].to_vec());
        }
        at += 8 + n + (n & 1);
    }
    out
}

fn fixture(name: &str) -> String {
    format!("{}/tests/fixtures/avi/{name}", env!("CARGO_MANIFEST_DIR"))
}

/// x264's B-frames in an AVI stamped as the same encode in Matroska is, by picture order count.
#[test]
fn h264_pictures_are_stamped_in_presentation_order_from_their_poc() {
    let chunks = chunks_of(&fixture("h264_bf2.avi"));
    let mut r = Retime::new(Order::Poc, STEP, &[]);
    let (mut stamps, mut acts) = (Vec::new(), Vec::new());
    for (i, c) in chunks.iter().enumerate() {
        r.chunk(c, i as u64 * STEP, &mut acts);
        stamps.extend(std::iter::from_fn(|| r.take()));
    }
    r.finish(&mut acts);
    stamps.extend(std::iter::from_fn(|| r.take()));
    // ffprobe's packet pts of the same encode muxed to Matroska, ms
    let want = [
        0, 120, 40, 80, 240, 160, 200, 360, 280, 320, 440, 400, 480, 600, 520, 560, 720, 640, 680,
        840, 760, 800, 920, 880, 960,
    ];
    assert_eq!(stamps, want);
    assert!(acts.iter().all(|a| matches!(a, Act::Unit { .. })));
}

/// A unit of no picture, a delimiter alone, showed all that waited for their B-frames.
#[test]
fn a_unit_without_a_picture_leaves_the_order_of_the_others() {
    let mut chunks = chunks_of(&fixture("h264_bf2.avi"));
    let whole = chunks.len();
    let mut retime = Retime::new(Order::Poc, STEP, &[]);
    chunks.insert(2, vec![0, 0, 0, 1, 9, 0xF0]);
    let (mut stamps, mut acts) = (Vec::new(), Vec::new());
    for (at, chunk) in chunks.iter().enumerate() {
        retime.chunk(chunk, at as u64 * STEP, &mut acts);
        stamps.extend(std::iter::from_fn(|| retime.take()));
    }
    retime.finish(&mut acts);
    stamps.extend(std::iter::from_fn(|| retime.take()));
    assert_eq!(stamps.remove(2), 2 * STEP);
    let mut order: Vec<usize> = (0..whole).collect();
    order.sort_by_key(|&at| stamps[at]);
    assert_eq!(order[..10], [0, 2, 3, 1, 5, 6, 4, 8, 9, 7]);
}

fn ue(bits: &mut BitWriter, value: u32) {
    let width = 32 - (value + 1).leading_zeros();
    bits.u(0, width - 1);
    bits.u(value + 1, width);
}

const START: [u8; 4] = [0, 0, 0, 1];

/// Sets of ids 0 with a frame_num of 4 bits, an order count of 8, 16 references and a picture of 4
/// by 3 macroblocks. `reorder` is the depth a VUI states, `fields` lets a picture be a field.
fn avc_sets(profile: u32, reorder: Option<u32>, fields: bool) -> Vec<u8> {
    let mut sps = BitWriter::new();
    sps.u(0x67, 8);
    sps.u(profile, 8);
    sps.u(0, 8);
    sps.u(10, 8);
    [0, 0, 0, 4, 16].into_iter().for_each(|value| ue(&mut sps, value));
    sps.flag(false);
    [3, 2].into_iter().for_each(|value| ue(&mut sps, value));
    sps.flag(!fields);
    if fields {
        sps.flag(false);
    }
    // direct_8x8_inference_flag, no cropping
    sps.u(0b10, 2);
    sps.flag(reorder.is_some());
    if let Some(depth) = reorder {
        // a VUI of its bitstream_restriction alone
        sps.u(0, 8);
        sps.u(0b11, 2);
        [0, 0, 0, 0, depth, 16].into_iter().for_each(|value| ue(&mut sps, value));
    }
    sps.flag(true);
    let mut pps = BitWriter::new();
    pps.u(0x68, 8);
    [0, 0].into_iter().for_each(|value| ue(&mut pps, value));
    pps.u(0, 2);
    [0, 0, 0].into_iter().for_each(|value| ue(&mut pps, value));
    pps.u(0, 3);
    [0, 0, 0].into_iter().for_each(|value| ue(&mut pps, value));
    pps.u(0, 3);
    pps.flag(true);
    [&START[..], sps.as_bytes(), &START, pps.as_bytes()].concat()
}

/// A picture of one slice, an IDR where `key`, at order count `count`, a `field` true where it
/// is the bottom one, None for a stream of frames alone.
fn avc_picture(key: bool, num: u32, count: u32, field: Option<bool>) -> Vec<u8> {
    let mut slice = BitWriter::new();
    slice.u(if key { 0x65 } else { 0x41 }, 8);
    [0, if key { 7 } else { 5 }, 0].into_iter().for_each(|value| ue(&mut slice, value));
    slice.u(num % 16, 4);
    if let Some(bottom) = field {
        slice.flag(true);
        slice.flag(bottom);
    }
    if key {
        ue(&mut slice, 0);
    }
    // a zero octet at most, none to escape
    slice.u(count, 8);
    slice.u(0, 3);
    slice.u(0xA5A5, 16);
    [&START[..], slice.as_bytes()].concat()
}

/// The stamps of `units` in decode order, each unit with its time.
fn stamped(retime: &mut Retime, units: &[(Vec<u8>, u64)]) -> Vec<u64> {
    let (mut stamps, mut acts) = (Vec::new(), Vec::new());
    for (unit, slot) in units {
        retime.chunk(unit, *slot, &mut acts);
        stamps.extend(std::iter::from_fn(|| retime.take()));
    }
    retime.finish(&mut acts);
    stamps.extend(std::iter::from_fn(|| retime.take()));
    assert_eq!(retime.held(), 0);
    stamps
}

/// `units` a step apart, each stamp as the place its unit shows at.
fn places(retime: &mut Retime, units: Vec<Vec<u8>>) -> Vec<u64> {
    let timed: Vec<_> = units.into_iter().zip((0..).map(|nth| nth * STEP)).collect();
    stamped(retime, &timed).into_iter().map(|stamp| stamp / STEP).collect()
}

/// Order type 0 and no VUI, which E.2.1 lets reorder as deep as its 16 references.
#[test]
fn a_baseline_stream_waits_for_nothing() {
    let mut retime = Retime::new(Order::Poc, STEP, &avc_sets(66, None, false));
    assert_eq!(retime.sps.len(), 1);
    let mut acts = Vec::new();
    for nth in 0..12u32 {
        let unit = avc_picture(nth == 0, nth, 2 * nth, None);
        retime.chunk(&unit, u64::from(nth) * STEP, &mut acts);
        assert_eq!(retime.take(), Some(u64::from(nth) * STEP), "{nth}");
    }
}

/// The reorder depth is of frames. Counted by units a frame of two fields used it up twice and
/// its pictures showed ahead of the B ones behind them.
#[test]
fn a_field_is_half_a_frame_of_the_reorder_depth() {
    // an IDR, then a P, a B referred to and two more, twice
    let frames = [0, 4, 2, 1, 3, 8, 6, 5, 7];
    let whole = |nth: usize| avc_picture(nth == 0, nth as u32, 2 * frames[nth], None);
    let mut retime = Retime::new(Order::Poc, STEP, &avc_sets(77, Some(2), false));
    let by_frame = places(&mut retime, (0..frames.len()).map(whole).collect());
    assert_eq!(by_frame, frames.map(u64::from));
    for bottom_first in [false, true] {
        let fields = (0..frames.len()).flat_map(|nth| {
            [false, true].map(|second| {
                let count = 2 * frames[nth] + u32::from(second);
                let bottom = second != bottom_first;
                avc_picture(nth == 0 && !second, nth as u32, count, Some(bottom))
            })
        });
        let mut retime = Retime::new(Order::Poc, STEP, &avc_sets(77, Some(2), true));
        let by_field = places(&mut retime, fields.collect());
        let want: Vec<u64> = by_frame.iter().flat_map(|place| [2 * place, 2 * place + 1]).collect();
        assert_eq!(by_field, want, "bottom first {bottom_first}");
    }
}

/// Fields of the deepest reorder there is are not cut off by the bound on what is held.
#[test]
fn a_reorder_of_16_frames_of_fields_is_held() {
    let mut retime = Retime::new(Order::Poc, STEP, &avc_sets(77, None, true));
    assert_eq!(retime.sps[0].num_reorder_frames(), 16);
    // the frame behind the IDR shows last, behind 16 more
    let field = |frame: u32, count: u32, bottom: bool| {
        avc_picture(frame == 0 && !bottom, frame, 2 * count + u32::from(bottom), Some(bottom))
    };
    let counts = [0, 17].into_iter().chain(1..17);
    let units = (0..)
        .zip(counts.clone())
        .flat_map(|(frame, count)| [false, true].map(|bottom| field(frame, count, bottom)));
    let want: Vec<u64> =
        counts.flat_map(|count| [2 * count, 2 * count + 1]).map(u64::from).collect();
    assert_eq!(places(&mut retime, units.collect()), want);
}

/// MPEG-2 pictures that are fields, the second of an I frame is a P one.
#[test]
fn both_fields_of_an_mpeg2_frame_wait_for_the_next() {
    let picture = |kind: u8, num: u8, structure: u8| {
        let mut unit = vec![0, 0, 1, 0, num >> 2, num << 6 | kind << 3, 0, 0];
        unit.extend([0, 0, 1, 0xB5, 0x8F, 0xFF, 0xF0 | structure, 0x80, 0, 0, 0, 1, 1, 0x55]);
        unit
    };
    let (i, p, b) = (1, 2, 3);
    let frames = [(i, 0), (p, 3), (b, 1), (b, 2), (p, 6), (b, 4), (b, 5)];
    let whole = frames.map(|(kind, num)| picture(kind, num, 3)).to_vec();
    let mut retime = Retime::new(Order::Picture, STEP, &[]);
    let by_frame = places(&mut retime, whole);
    assert_eq!(by_frame, [0, 3, 1, 2, 6, 4, 5]);
    for (first, second) in [(1, 2), (2, 1)] {
        let fields = frames.iter().flat_map(|&(kind, num)| {
            let other = if kind == i { p } else { kind };
            [picture(kind, num, first), picture(other, num, second)]
        });
        let mut retime = Retime::new(Order::Picture, STEP, &[]);
        let by_field = places(&mut retime, fields.collect());
        let want: Vec<u64> = by_frame.iter().flat_map(|place| [2 * place, 2 * place + 1]).collect();
        assert_eq!(by_field, want);
    }
}

/// x265's sets of a 96 by 64 stream with three B-frames.
const HEVC_SETS: [&[u8]; 3] = [
    b"\x40\x01\x0c\x01\xff\xff\x01\x60\0\0\x03\0\x90\0\0\x03\0\0\x03\0\x1e\x95\x98\x09",
    b"\x42\x01\x01\x01\x60\0\0\x03\0\x90\0\0\x03\0\0\x03\0\x1e\xa0\x30\x81\x05\x96\x56\x69\
      \x24\xca\xf0\x16\x80\x80\0\0\x03\0\x80\0\0\x0c\x84",
    b"\x44\x01\xc1\x72\xb4\x22\x40",
];
const TRAIL_N: u8 = 0;
const TRAIL_R: u8 = 1;
const BLA_N_LP: u8 = 18;
const IDR: u8 = 20;
const CRA: u8 = 21;

fn hevc_head() -> Vec<u8> {
    HEVC_SETS.iter().flat_map(|set| [&START[..], set].concat()).collect()
}

/// A picture of one I slice, `lsb` its order count of 8 bits.
fn hevc_picture(kind: u8, lsb: u32) -> Vec<u8> {
    let mut slice = BitWriter::new();
    slice.flag(true);
    if h265parse::is_irap(kind) {
        slice.flag(false);
    }
    [0, 2].into_iter().for_each(|value| ue(&mut slice, value));
    if !h265parse::is_idr(kind) {
        slice.u(lsb, 8);
        // a reference picture set of its own, empty
        slice.flag(false);
        [0, 0].into_iter().for_each(|value| ue(&mut slice, value));
    }
    slice.u(0xA5A5, 16);
    slice.u(0xA5A5, 16);
    [&START[..], &[kind << 1, 1], slice.as_bytes()].concat()
}

/// A sequence starts over at an IDR or BLA picture and at a CRA one behind an end of sequence.
/// Its order counts do not compare with those before, whose pictures all show first.
#[test]
fn hevc_pictures_behind_a_new_start_show_behind_those_before() {
    let before = [(IDR, 0), (TRAIL_R, 4), (TRAIL_R, 2)];
    let run = |start: u8, ended: bool| {
        let mut units: Vec<_> = before.iter().map(|&(kind, lsb)| hevc_picture(kind, lsb)).collect();
        if ended {
            units[2].extend([0, 0, 1, h265parse::NAL_EOS << 1, 1]);
        }
        units.extend([(start, 1), (TRAIL_R, 3)].map(|(kind, lsb)| hevc_picture(kind, lsb)));
        places(&mut Retime::new(Order::HevcPoc, STEP, &hevc_head()), units)
    };
    for (start, ended) in [(IDR, false), (BLA_N_LP, false), (CRA, true)] {
        assert_eq!(run(start, ended), [0, 2, 1, 3, 4], "type {start}");
    }
    // one that starts nothing counts on, here as the second of all
    assert_eq!(run(CRA, false), [0, 4, 2, 1, 3]);
}

/// The sets a stream has in band alone order it.
#[test]
fn hevc_sets_in_band_order_the_pictures() {
    let pictures = [(IDR, 0), (TRAIL_R, 4), (TRAIL_R, 2), (TRAIL_N, 1), (TRAIL_N, 3)];
    let mut units: Vec<_> = pictures.iter().map(|&(kind, lsb)| hevc_picture(kind, lsb)).collect();
    units[0].splice(..0, hevc_head());
    let mut retime = Retime::new(Order::HevcPoc, STEP, &[]);
    assert_eq!(places(&mut retime, units), [0, 4, 2, 1, 3]);
}

/// A run behind a seek counts from its own pictures, not from the last ones before the seek.
#[test]
fn a_reset_forgets_the_order_counts() {
    // a key, one half the count's range on, and then two no later picture counts from
    let hevc = [(IDR, 0), (TRAIL_R, 100), (TRAIL_R, 140)];
    let hevc = hevc.map(|(kind, lsb)| hevc_picture(kind, lsb)).to_vec();
    let avc = [(true, 0), (false, 100), (false, 140)];
    let avc = avc.map(|(key, count)| avc_picture(key, count / 2, count, None)).to_vec();
    let apart = [14, 10].map(|count| {
        let mut picture = avc_picture(false, 5, count, None);
        picture[START.len()] = 0x01;
        picture
    });
    // the first field of a frame, and then both of another of its number
    let lone = vec![avc_picture(true, 3, 0, Some(false))];
    let field = |num, count, bottom| avc_picture(false, num, count, Some(bottom));
    let pairs = [(3, 28), (4, 20), (5, 36), (6, 32)];
    let pairs = pairs.map(|(num, count)| [field(num, count, true), field(num, count + 1, false)]);
    let hevc_apart = [14, 10].map(|lsb| hevc_picture(TRAIL_N, lsb)).to_vec();
    let cases = [
        (Order::HevcPoc, hevc_head(), hevc, hevc_apart),
        (Order::Poc, avc_sets(77, Some(2), false), avc, apart.to_vec()),
        (Order::Poc, avc_sets(77, Some(1), true), lone, pairs.concat()),
    ];
    for (order, head, before, behind) in cases {
        let what = format!("{order:?}, {} units", behind.len());
        let mut retime = Retime::new(order, STEP, &head);
        let fresh = places(&mut Retime::new(order, STEP, &head), behind.clone());
        // nothing behind the last tells it is whole
        let mut acts = Vec::new();
        for (unit, nth) in before.iter().zip(0..) {
            retime.chunk(unit, nth * STEP, &mut acts);
        }
        retime.reset();
        assert_eq!(places(&mut retime, behind), fresh, "{what}");
        assert!(!fresh.is_sorted(), "{what}, {fresh:?}");
    }
}

/// Times that start over with a new sequence, as in a file joined from two, are not given to the
/// pictures still waiting before it.
#[test]
fn a_new_sequence_leaves_the_pictures_before_it_their_times() {
    let hevc = [(IDR, 0), (TRAIL_R, 4), (TRAIL_R, 2)].map(|(kind, lsb)| hevc_picture(kind, lsb));
    let avc = [(true, 0), (false, 4), (false, 2)]
        .map(|(key, count)| avc_picture(key, count / 2, count, None));
    let heads = [hevc_head(), avc_sets(77, Some(2), false)];
    for (order, head, units) in [(Order::HevcPoc, &heads[0], hevc), (Order::Poc, &heads[1], avc)] {
        let times = [10, 11, 12, 0, 1, 2].map(|nth| nth * STEP);
        let timed: Vec<_> = units.iter().chain(&units).cloned().zip(times).collect();
        let stamps = stamped(&mut Retime::new(order, STEP, head), &timed);
        assert_eq!(stamps, [10, 12, 11, 0, 2, 1].map(|nth| nth * STEP), "{order:?}");
    }
}

/// A stashed B-VOP keeps its bytes once every unit before it is out.
#[test]
fn a_stash_outlives_the_units_before_it() {
    let mut reorder = Reorder::new(Retime::new(Order::Vop, STEP, &vol()), BufferFlags::DELTA);
    let (first, second) = (vop(1, true, 8), vop(2, true, 4));
    reorder.push(&[&first[..], &second].concat(), Some(0), BufferFlags::KEYFRAME, None);
    reorder.show_front();
    assert_eq!(reorder.front().unwrap().1.bytes, first);
    reorder.pop();
    assert!(reorder.front().is_none());
    // the byte DivX holds its place with
    reorder.push(&[0x7F], Some(STEP), BufferFlags::DELTA, None);
    assert_eq!(reorder.front().unwrap().1.bytes, second);
    assert_eq!(reorder.front().unwrap().0, STEP);
}

/// Large units that never show, as a hostile file has them, go out by their octets.
#[test]
fn what_waits_is_bounded_by_its_octets() {
    let mut reorder = Reorder::new(Retime::new(Order::Poc, STEP, &[]), BufferFlags::DELTA);
    // sets of a depth of 16, and slices that count up from the first shown last
    let mut chunks = chunks_of(&fixture("h264_bf2.avi"));
    chunks.truncate(2);
    for (at, chunk) in chunks.iter_mut().enumerate() {
        chunk.resize(MOST_BYTES * 2 / 3, 0xFF);
        reorder.push(chunk, Some(at as u64 * STEP), BufferFlags::DELTA, None);
    }
    assert!(reorder.rt.waiting.is_empty(), "past the bound all show");
    let out = std::iter::from_fn(|| {
        let stamp = reorder.front()?.0;
        reorder.pop();
        Some(stamp)
    });
    assert_eq!(out.count(), 2);
    assert!(reorder.arena.is_empty());
}

/// ffmpeg's MPEG-4 part 2 with two B-VOPs, an open GOP at the second I-VOP.
#[test]
fn mpeg4_vops_are_stamped_as_the_same_encode_in_matroska() {
    let chunks = chunks_of(&fixture("mpeg4_bf2.avi"));
    let timed: Vec<_> = chunks.into_iter().enumerate().map(|(i, c)| (c, i as u64 * STEP)).collect();
    let (stamps, _) = run(&[], &timed);
    let want = [
        0, 120, 40, 80, 240, 160, 200, 360, 280, 320, 480, 400, 440, 600, 520, 560, 720, 640, 680,
        840, 760, 800, 960, 880, 920,
    ];
    assert_eq!(stamps, want);
}

/// XviD's packed file, every coded VOP once, in presentation order by their stamps.
#[test]
fn an_xvid_packed_file_unpacks_to_each_picture_once() {
    let d = std::fs::read(fixture("xvid_bf2.avi")).unwrap();
    let movi = d.windows(4).position(|w| w == b"movi").unwrap() + 4;
    // an empty chunk is a dropped frame, it takes its time on the demuxer's clock but goes
    // nowhere, XviD's two ahead of the first packed chunk are its B-frame delay
    let (mut timed, mut chunks) = (Vec::new(), 0u64);
    let mut at = movi;
    while at + 8 <= d.len() && &d[at..at + 4] != b"idx1" {
        let n = u32::from_le_bytes([d[at + 4], d[at + 5], d[at + 6], d[at + 7]]) as usize;
        if n > 0 {
            timed.push((d[at + 8..at + 8 + n].to_vec(), chunks * STEP));
        }
        chunks += 1;
        at += 8 + n + (n & 1);
    }
    assert_eq!((chunks, timed.len()), (25, 23));
    let (stamps, acts) = run(&[], &timed);
    let units = acts.iter().filter(|a| matches!(a, Act::Unit { .. } | Act::Unstash)).count();
    assert_eq!(stamps.len(), units);
    // VfW's one chunk a frame never let the last B-VOP out
    assert_eq!(units, 24, "every coded picture once");
    let mut sorted = stamps.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), stamps.len(), "no two at one time, {stamps:?}");
    // I0 holds through the delay, B1 and B2 show at chunks 3 and 4, P3 at 5, ffmpeg puts B2 at 4
    assert_eq!(&stamps[..4], [0, 5, 3, 4].map(|k| k * STEP));
}

/// A first unit that never shows, a corrupt stream's, holds no more than `MOST_HELD`.
#[test]
fn a_unit_that_never_shows_holds_a_bounded_queue() {
    let mut r = Retime::new(Order::Vop, STEP, &vol());
    let mut acts = Vec::new();
    r.chunk(&vop(0, true, 6), 0, &mut acts);
    let mut out = 0;
    for i in 1..200u64 {
        r.chunk(&vop(2, true, 6), i * STEP, &mut acts);
        out += std::iter::from_fn(|| r.take()).count();
        assert!(r.held() <= MOST_HELD + 1, "{}", r.held());
    }
    assert!(out > 150);
}

/// A chunk without a VOP has nothing to order by, it goes as it came, a lone stuffing byte
/// with no B-VOP waiting goes nowhere.
#[test]
fn a_chunk_without_a_vop_goes_as_it_came() {
    let chunks = vec![(vec![7u8; 30], 0), (vec![0x7F], STEP), (vec![8u8; 30], 2 * STEP)];
    let (stamps, acts) = run(&[], &chunks);
    assert_eq!(stamps, [0, 2 * STEP]);
    assert_eq!(acts, [Act::Unit { from: 0, to: 30 }; 2]);
}

/// Bytes of a small alphabet, start codes everywhere, against a walk of every byte.
#[test]
fn the_vop_scan_finds_what_a_byte_walk_does() {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut below = |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n) as usize
    };
    for _ in 0..2_000 {
        let len = below(120);
        let data: Vec<u8> =
            (0..len).map(|_| [0, 0, 0, 1, 1, 0xB6, 0x20, 0x2F, 0x30][below(9)]).collect();
        let (mut vops, mut count, mut vol) = ([0; MOST_VOPS], 0, None);
        for at in 0..len.saturating_sub(3) {
            match data[at..at + 4] {
                [0, 0, 1, 0xB6] => {
                    if let Some(vop) = vops.get_mut(count) {
                        *vop = at;
                    }
                    count += 1;
                }
                [0, 0, 1, 0x20..=0x2F] => vol = vol.or(Some(at)),
                _ => {}
            }
        }
        assert_eq!(starts(&data), (vops, count, vol), "{data:?}");
    }
}
