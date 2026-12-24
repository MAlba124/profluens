//! A decoder that counts samples against a pause in its packets' stamps.

use profluens_core::harness::Harness;
use profluens_core::time::Timestamp;

const MS: u64 = 1_000_000;

/// Feeds `packets` stamped in whole milliseconds as Matroska does, those from the middle on
/// `pause_ms` later. The sound before and behind the pause has to run on without a break, and the
/// pause has to open where the middle packet says, to within `slack_ms`.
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
