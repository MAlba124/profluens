//! The pictures handed to the GPU since the last key frame, kept to hand them over again when the
//! driver lost one to a reset of the video engine. The driver keeps probabilities, segment ids and
//! motion vectors between pictures and only a key frame starts them over, so a redo runs from the
//! key frame, each picture into the surface it had.

use crate::ffi;

/// A longer run is let go. The resets seen on Gen9 come within a few pictures of a key frame.
const MAX_PICTURES: usize = 32;
const MAX_BYTES: usize = 8 << 20;

pub(crate) struct Sent {
    pub pic: ffi::VADecPictureParameterBufferVP9,
    pub slice: ffi::VASliceParameterBufferVP9,
    pub target: ffi::VASurfaceID,
    start: usize,
    end: usize,
}

pub(crate) struct Redo {
    sent: Vec<Sent>,
    bytes: Vec<u8>,
    /// The first pictures of `sent`, known to be decoded.
    good: usize,
    /// `sent` holds every picture since a key frame.
    whole: bool,
}

impl Redo {
    // Cold: once per element, `bytes` grows to the largest run and stays.
    #[allow(clippy::disallowed_methods)]
    pub fn new() -> Redo {
        Redo { sent: Vec::with_capacity(MAX_PICTURES), bytes: Vec::new(), good: 0, whole: false }
    }

    pub fn forget(&mut self) {
        self.sent.clear();
        self.bytes.clear();
        self.good = 0;
        self.whole = false;
    }

    pub fn push(
        &mut self,
        key: bool,
        pic: ffi::VADecPictureParameterBufferVP9,
        slice: ffi::VASliceParameterBufferVP9,
        frame: &[u8],
        target: ffi::VASurfaceID,
    ) {
        if key {
            self.forget();
            self.whole = true;
        }
        if !self.whole {
            return;
        }
        let start = self.bytes.len();
        if self.sent.len() == MAX_PICTURES || start + frame.len() > MAX_BYTES {
            self.forget();
            return;
        }
        self.bytes.extend_from_slice(frame);
        self.sent.push(Sent { pic, slice, target, start, end: self.bytes.len() });
    }

    /// The pictures up to the last one decoded to `target` whose fate is not known.
    pub fn unsure(&self, target: ffi::VASurfaceID) -> std::ops::Range<usize> {
        let end = self.sent.iter().rposition(|s| s.target == target).map_or(0, |at| at + 1);
        self.good.min(end)..end
    }

    pub fn target(&self, at: usize) -> ffi::VASurfaceID {
        self.sent[at].target
    }

    pub fn known_good(&mut self, count: usize) {
        self.good = self.good.max(count);
    }

    /// Every picture again, none known to be decoded.
    pub fn again(&mut self) -> impl Iterator<Item = (&Sent, &[u8])> {
        self.good = 0;
        self.sent.iter().map(|s| (s, &self.bytes[s.start..s.end]))
    }

    pub fn len(&self) -> usize {
        self.sent.len()
    }
}

#[cfg(test)]
// Test code. The allocation ban is for element hot paths.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    fn push(redo: &mut Redo, key: bool, frame: &[u8], target: u32) {
        // SAFETY: plain integers and arrays of them, all zero is valid.
        let (pic, slice) = unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
        redo.push(key, pic, slice, frame, target);
    }

    fn sent(redo: &mut Redo) -> Vec<(u32, Vec<u8>)> {
        redo.again().map(|(s, bytes)| (s.target, bytes.to_vec())).collect()
    }

    #[test]
    fn a_run_starts_at_a_key_frame_and_comes_back_in_order() {
        let mut redo = Redo::new();
        push(&mut redo, false, b"before", 1);
        assert_eq!(redo.len(), 0, "no key frame yet");
        push(&mut redo, true, b"old", 1);
        push(&mut redo, true, b"key", 2);
        push(&mut redo, false, b"one", 3);
        push(&mut redo, false, b"", 2);
        let want = [(2, b"key".to_vec()), (3, b"one".to_vec()), (2, Vec::new())];
        assert_eq!(sent(&mut redo), want);
    }

    #[test]
    fn pictures_known_good_are_not_asked_about_until_they_run_again() {
        let mut redo = Redo::new();
        for (at, target) in [5, 6, 7, 6].into_iter().enumerate() {
            push(&mut redo, at == 0, b"x", target);
        }
        assert_eq!(redo.unsure(5), 0..1);
        assert_eq!(redo.unsure(6), 0..4, "the last picture decoded to it");
        assert_eq!(redo.unsure(9), 0..0);
        redo.known_good(3);
        assert_eq!(redo.unsure(6), 3..4);
        assert!(redo.unsure(7).is_empty());
        sent(&mut redo);
        assert_eq!(redo.unsure(7), 0..3);
    }

    #[test]
    fn a_run_past_its_bounds_is_let_go_up_to_the_next_key_frame() {
        let mut redo = Redo::new();
        for at in 0..MAX_PICTURES {
            push(&mut redo, at == 0, b"x", at as u32);
        }
        assert_eq!(redo.len(), MAX_PICTURES);
        push(&mut redo, false, b"x", 1);
        push(&mut redo, false, b"x", 1);
        assert_eq!(redo.len(), 0, "too many pictures");
        push(&mut redo, true, b"key", 1);
        push(&mut redo, false, &vec![0; MAX_BYTES], 2);
        assert_eq!(redo.len(), 0, "too many bytes");
    }
}
