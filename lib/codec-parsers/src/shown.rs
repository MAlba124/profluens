//! Whether a coded unit puts a picture out, for the families whose streams hold hidden frames.

/// The most frames a VP9 superframe holds.
pub const VP9_FRAMES_MAX: usize = 8;
const SUPERFRAME_MARKER: u8 = 0b110;

/// Whether `unit` shows a picture. True for a family without hidden frames and for bytes that are
/// no frame.
pub fn unit(family: &str, unit: &[u8]) -> bool {
    match family {
        "vp8" => unit.first().is_none_or(|tag| tag & 0x10 != 0),
        "vp9" => {
            let mut ranges = [(0, 0); VP9_FRAMES_MAX];
            let count = vp9_frames(unit, &mut ranges);
            let shows = |&(start, end): &(usize, usize)| match unit[start..end].first() {
                Some(first) if first >> 6 == 2 => vp9_frame(&unit[start..end]),
                _ => true,
            };
            count == 0 || ranges[..count].iter().any(shows)
        }
        _ => true,
    }
}

/// Whether a VP9 frame is shown, a shown frame or one shown again, read from its first bits
/// without the header parse. False for a frame too short.
pub fn vp9_frame(frame: &[u8]) -> bool {
    let Some(&first) = frame.first() else {
        return false;
    };
    // frame_marker, profile_low_bit, profile_high_bit, reserved_zero for profile 3
    let at = if first >> 4 & 3 == 3 { 5 } else { 4 };
    let bit = |at: usize| first >> (7 - at) & 1 == 1;
    // show_existing_frame, or frame_type then show_frame
    bit(at) || bit(at + 2)
}

/// Writes the `(start, end)` ranges of the frames of a VP9 chunk in decode order and returns how
/// many. The whole chunk is one without a superframe index and with a malformed one (annex B.4),
/// an empty one holds none.
pub fn vp9_frames(chunk: &[u8], ranges: &mut [(usize, usize); VP9_FRAMES_MAX]) -> usize {
    if let Some(count) = superframe(chunk, ranges) {
        return count;
    }
    ranges[0] = (0, chunk.len());
    usize::from(!chunk.is_empty())
}

fn superframe(chunk: &[u8], ranges: &mut [(usize, usize); VP9_FRAMES_MAX]) -> Option<usize> {
    let &marker = chunk.last()?;
    if marker >> 5 != SUPERFRAME_MARKER {
        return None;
    }
    let size_bytes = usize::from(marker >> 3 & 3) + 1;
    let count = usize::from(marker & 7) + 1;
    let index_start = chunk.len().checked_sub(2 + count * size_bytes)?;
    if chunk[index_start] != marker {
        return None;
    }
    let sizes = chunk[index_start + 1..chunk.len() - 1].chunks_exact(size_bytes);
    let mut start = 0usize;
    for (range, size) in ranges.iter_mut().zip(sizes) {
        let len = size.iter().rev().fold(0usize, |len, &byte| len << 8 | usize::from(byte));
        let end = start.checked_add(len).filter(|&end| end <= index_start)?;
        *range = (start, end);
        start = end;
    }
    Some(count)
}

#[cfg(test)]
mod tests;
