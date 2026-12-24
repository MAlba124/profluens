//! A decoder that counts samples against pauses, overlaps, losses and wrong stamps in its packets.

use profluens_core::buffer::BufferFlags;
use profluens_core::harness::Harness;
use profluens_core::time::Timestamp;

const MS: u64 = 1_000_000;

/// Feeds `packets` stamped in whole milliseconds as Matroska does, those from the middle on
/// `pause_ms` later. The sound before and behind the pause has to run on without a break, and the
/// pause has to open where the middle packet says, to within `slack_ms`.
#[allow(dead_code)] // not every test file takes this
pub fn check(
    harness: &mut Harness,
    head: Option<&[u8]>,
    packets: &[(Vec<u8>, Timestamp)],
    pause_ms: u64,
    slack_ms: u64,
) {
    let middle = packets.len() / 2;
    if let Some(head) = head {
        let head = harness.alloc(head);
        harness.push(head).expect("push");
    }
    let mut out = Vec::new();
    for (index, (data, pts)) in packets.iter().enumerate() {
        let mut buf = harness.alloc(data);
        let late = if index >= middle { pause_ms } else { 0 };
        buf.pts = Timestamp((pts.0 + MS / 2) / MS * MS + late * MS);
        harness.push(buf).expect("push");
        out.extend(harness.drain_outputs());
    }
    out.extend(harness.eos().expect("eos"));
    let breaks: Vec<(u64, u64)> = out
        .windows(2)
        .map(|pair| (pair[0].pts.0 + pair[0].duration.0, pair[1].pts.0))
        .filter(|(end, start)| end.abs_diff(*start) > MS / 10)
        .collect();
    let [(end, start)] = breaks[..] else {
        panic!("one pause of {pause_ms} ms, got {breaks:?}");
    };
    let (due_end, due_start) = (packets[middle].1.0, packets[middle].1.0 + pause_ms * MS);
    assert!(end.abs_diff(due_end) <= slack_ms * MS, "ends at {end}, not {due_end}");
    assert!(start.abs_diff(due_start) <= slack_ms * MS, "back at {start}, not {due_start}");
}

/// What a decoder put out, the pieces as `(start, end)` in ns joined where they run on.
struct Played {
    runs: Vec<(u64, u64)>,
    bytes: Vec<u8>,
}

impl Played {
    /// The bytes `ns` of the first run take.
    fn bytes_in(&self, ns: u64) -> usize {
        let (start, end) = self.runs[0];
        (u128::from(ns) * self.bytes.len() as u128 / u128::from(end - start)) as usize
    }
}

fn play(harness: &mut Harness, head: Option<&[u8]>, packets: &[(&[u8], u64)]) -> Played {
    play_without(harness, head, packets, 0..0)
}

/// Those in `unheard` are flagged to be decoded and not presented.
fn play_without(
    harness: &mut Harness,
    head: Option<&[u8]>,
    packets: &[(&[u8], u64)],
    unheard: std::ops::Range<usize>,
) -> Played {
    if let Some(head) = head {
        let head = harness.alloc(head);
        harness.push(head).expect("push");
    }
    let mut out = Vec::new();
    for (index, (data, pts)) in packets.iter().enumerate() {
        let mut buf = harness.alloc(data);
        buf.pts = Timestamp(*pts);
        if unheard.contains(&index) {
            buf.flags = BufferFlags::DECODE_ONLY;
        }
        harness.push(buf).expect("push");
        out.extend(harness.drain_outputs());
    }
    out.extend(harness.eos().expect("eos"));
    let mut played = Played { runs: Vec::new(), bytes: Vec::new() };
    for buf in &out {
        let (start, end) = (buf.pts.0, buf.pts.0 + buf.duration.0);
        match played.runs.last_mut().filter(|run| run.1.abs_diff(start) < MS / 10) {
            Some(run) => run.1 = end,
            None => played.runs.push((start, end)),
        }
        played.bytes.extend_from_slice(buf.memory.data());
    }
    played
}

/// Feeds `packets` stamped in whole milliseconds with one lost, with one stamp wrong, and with an
/// overlap from the middle on.
#[allow(dead_code)] // not every test file that takes `check` takes this
pub fn check_stamps(
    new: &dyn Fn() -> Harness,
    head: Option<&[u8]>,
    packets: &[(Vec<u8>, Timestamp)],
) {
    let middle = packets.len() / 2;
    let stamped = rounded(packets);
    let plain = play(&mut new(), head, &stamped);
    let [(_, ends)] = plain.runs[..] else { panic!("plain packets run on, {:?}", plain.runs) };

    for off_ms in [-150, 150, 1_500] {
        let mut wrong = stamped.clone();
        wrong[middle].1 = wrong[middle].1.saturating_add_signed(off_ms * MS as i64);
        let got = play(&mut new(), head, &wrong);
        assert_eq!(got.runs, plain.runs, "one stamp {off_ms} ms off moves nothing");
        assert!(got.bytes == plain.bytes, "one stamp {off_ms} ms off loses nothing");
    }

    let mut lossy = stamped.clone();
    lossy.remove(middle);
    let got = play(&mut new(), head, &lossy);
    let hole = packets[middle + 1].1.0 - packets[middle].1.0;
    let [(_, gone), (back, end)] = got.runs[..] else {
        panic!("one hole behind a lost packet, {:?}", got.runs)
    };
    assert!((back - gone).abs_diff(hole) <= 3 * MS, "{gone} to {back}, not {hole}");
    assert!(end.abs_diff(ends) <= 3 * MS, "ends at {end}, not {ends}");

    for over_ms in [60, 300] {
        let mut over = stamped.clone();
        over[middle..].iter_mut().for_each(|(_, pts)| *pts -= over_ms * MS);
        let got = play(&mut new(), head, &over);
        let [(_, end)] = got.runs[..] else { panic!("no hole at an overlap, {:?}", got.runs) };
        let due = ends - over_ms * MS;
        assert!(end.abs_diff(due) <= 3 * MS, "{over_ms} ms over end at {end}, not {due}");
        let (kept, all) = (got.bytes.len() as u64, plain.bytes.len() as u64);
        let cut = (all - kept) * (plain.runs[0].1 - plain.runs[0].0) / all;
        assert!(cut.abs_diff(over_ms * MS) <= 3 * MS, "{over_ms} ms over, {cut} ns cut");
    }
}

/// Leaves out some packets in the middle, then those at the front. What is heard is the sound of
/// the whole stream less theirs, at its time.
#[allow(dead_code)] // not every test file that takes `check` takes this
pub fn check_unheard(
    new: &dyn Fn() -> Harness,
    head: Option<&[u8]>,
    packets: &[(Vec<u8>, Timestamp)],
) {
    let some = packets.len() / 2..packets.len() / 2 + 7;
    let stamped = rounded(packets);
    let plain = play(&mut new(), head, &stamped);
    let got = play_without(&mut new(), head, &stamped, some.clone());
    let (starts, ends) = plain.runs[0];
    let hole = packets[some.end].1.0 - packets[some.start].1.0;
    let [(first, gone), (back, end)] = got.runs[..] else {
        panic!("one hole in the middle, {:?}", got.runs)
    };
    assert_eq!((first, end.abs_diff(ends) <= 3 * MS), (starts, true), "{:?}", got.runs);
    assert!((back - gone).abs_diff(hole) <= 3 * MS, "{gone} to {back}, not {hole}");
    let front = plain.bytes_in(gone - starts - 3 * MS);
    assert!(got.bytes[..front] == plain.bytes[..front], "ahead of the hole");
    let behind = plain.bytes.len() - plain.bytes_in(end - back - 3 * MS);
    assert!(got.bytes.ends_with(&plain.bytes[behind..]), "behind the hole");
    check_unheard_ahead(new, head, packets);
}

/// Leaves out the first half, its stamps cut to zero as those before zero in Matroska.
#[allow(dead_code)] // not every test file that takes `check` takes this
pub fn check_unheard_ahead(
    new: &dyn Fn() -> Harness,
    head: Option<&[u8]>,
    packets: &[(Vec<u8>, Timestamp)],
) {
    let middle = packets.len() / 2;
    let mut stamped = rounded(packets);
    let plain = play(&mut new(), head, &stamped);
    let [(_, ends)] = plain.runs[..] else { panic!("plain packets run on, {:?}", plain.runs) };
    stamped[..middle].iter_mut().for_each(|(_, pts)| *pts = 0);
    let got = play_without(&mut new(), head, &stamped, 0..middle);
    let [(start, end)] = got.runs[..] else { panic!("no hole in the front, {:?}", got.runs) };
    let due = packets[middle].1.0;
    assert!(start.abs_diff(due) <= 30 * MS, "starts at {start}, not {due}");
    assert!(end.abs_diff(ends) <= 3 * MS, "ends at {end}, not {ends}");
    let (len, want) = (got.bytes.len(), plain.bytes_in(end - start));
    assert!(want.abs_diff(len) <= plain.bytes_in(MS), "{start} to {end}, {len} bytes");
    assert!(plain.bytes.ends_with(&got.bytes), "the same sound");
}

fn rounded(packets: &[(Vec<u8>, Timestamp)]) -> Vec<(&[u8], u64)> {
    packets.iter().map(|(data, pts)| (&data[..], (pts.0 + MS / 2) / MS * MS)).collect()
}
