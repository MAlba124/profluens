use crate::annexb;
use crate::bits::{BitReader, de_emulate};
use crate::h265parse::is_irap;
use crate::prefixed::is_stray;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NalSyntax {
    Avc,
    Hevc,
}

/// The NAL length field size an avcC or hvcC states, 4 when it states none.
pub fn length_size(syntax: NalSyntax, config: &[u8]) -> u8 {
    let at = match syntax {
        NalSyntax::Avc => 4,
        NalSyntax::Hevc => 21,
    };
    config.get(at).map_or(4, |b| (b & 3) + 1)
}

/// Whether a sample opens at a random access point. IDR, CRA and BLA pictures are one, so is
/// an H.264 picture a recovery point SEI leads, an I slice of a trailing picture is not.
/// None when its NAL units do not parse or hold no picture. Length prefixed units are tried
/// first, Annex B start codes when the lengths do not tile the sample but for octets too few for
/// one more, as the units are taken to a decoder. A `len_size` of 0 is Annex B alone.
pub fn random_access(syntax: NalSyntax, len_size: u8, sample: &[u8]) -> Option<bool> {
    if tiles(len_size, sample) {
        return classify(syntax, Prefixed { rest: sample, len: usize::from(len_size) });
    }
    classify(syntax, annexb::nals(sample))
}

/// The type of the NAL unit `sample`'s first slice is in, read as [`random_access`] does. None
/// where it holds none.
fn first_slice(syntax: NalSyntax, len_size: u8, sample: &[u8]) -> Option<u8> {
    let slice = |nal: &[u8]| {
        let head = *nal.first()?;
        match syntax {
            NalSyntax::Avc => Some(head & 0x1f).filter(|kind| (1..=5).contains(kind)),
            NalSyntax::Hevc => Some((head >> 1) & 0x3f).filter(|kind| *kind <= 31),
        }
    };
    if tiles(len_size, sample) {
        return Prefixed { rest: sample, len: usize::from(len_size) }.find_map(slice);
    }
    annexb::nals(sample).find_map(slice)
}

/// Whether the random access point `sample` may be followed by pictures shown before it that
/// refer to pictures decoded before it, an H.264 one that is no IDR and an HEVC CRA or
/// BLA_W_LP.
pub fn is_open(syntax: NalSyntax, len_size: u8, sample: &[u8]) -> bool {
    let kind = first_slice(syntax, len_size, sample);
    match syntax {
        NalSyntax::Avc => kind.is_some_and(|kind| kind != 5),
        NalSyntax::Hevc => matches!(kind, Some(16 | 21)),
    }
}

/// Whether the picture `sample`, shown before the open random access point it is decoded behind,
/// may refer to pictures before that. HEVC says so (RASL, 7.4.2.2), H.264 does not and every one
/// may.
pub fn leads_open(syntax: NalSyntax, len_size: u8, sample: &[u8]) -> bool {
    match syntax {
        NalSyntax::Avc => true,
        NalSyntax::Hevc => matches!(first_slice(syntax, len_size, sample), Some(8 | 9)),
    }
}

/// Whether every slice of the H.264 picture `sample`, or of the first field of a pair, is an I or
/// SI one, so it decodes by itself. False for HEVC, a slice header there needs its PPS.
pub fn is_intra(syntax: NalSyntax, len_size: u8, sample: &[u8]) -> bool {
    if syntax != NalSyntax::Avc {
        return false;
    }
    if tiles(len_size, sample) {
        return all_intra(Prefixed { rest: sample, len: usize::from(len_size) });
    }
    all_intra(annexb::nals(sample))
}

fn all_intra<'a>(nals: impl Iterator<Item = &'a [u8]>) -> bool {
    let mut slices = nals.filter(|nal| nal.first().is_some_and(|head| head & 0x1b == 1)).peekable();
    slices.peek().is_some()
        && slices
            .enumerate()
            .map_while(|(n, nal)| {
                // the two Exp-Golomb codes ahead of the type and the type end in these
                let mut body = [0u8; 16];
                let len = de_emulate(&nal[1..], &mut body);
                let mut bits = BitReader::new(&body[..len]);
                let (first_mb, kind) = (bits.ue(), bits.ue() % 5);
                // the second field of a pair refers to the first
                let second = n > 0 && first_mb == 0;
                (!second).then(|| !bits.overran() && matches!(kind, 2 | 4))
            })
            .all(|intra| intra)
}

fn tiles(len_size: u8, sample: &[u8]) -> bool {
    let len = usize::from(len_size);
    if !(1..=4).contains(&len) || sample.is_empty() {
        return false;
    }
    let mut at = 0usize;
    while at < sample.len() && !is_stray(sample.len(), at, len) {
        let Some(n) = prefix(&sample[at..], len) else { return false };
        at = at.saturating_add(len).saturating_add(n);
    }
    at <= sample.len()
}

fn prefix(b: &[u8], len: usize) -> Option<usize> {
    let field = b.get(..len)?;
    Some(field.iter().fold(0usize, |v, &x| (v << 8) | usize::from(x)))
}

struct Prefixed<'a> {
    rest: &'a [u8],
    len: usize,
}

impl<'a> Iterator for Prefixed<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let n = prefix(self.rest, self.len)?;
        let nal = self.rest.get(self.len..self.len.checked_add(n)?)?;
        self.rest = &self.rest[self.len + n..];
        Some(nal)
    }
}

fn classify<'a>(syntax: NalSyntax, nals: impl Iterator<Item = &'a [u8]>) -> Option<bool> {
    let mut recovery = false;
    for nal in nals {
        let Some(&h) = nal.first() else { continue };
        if h & 0x80 != 0 {
            return None;
        }
        match syntax {
            NalSyntax::Hevc => {
                let t = (h >> 1) & 0x3f;
                if t <= 31 {
                    return Some(is_irap(t));
                }
            }
            NalSyntax::Avc => match h & 0x1f {
                5 => return Some(true),
                1..=4 => return Some(recovery),
                6 => recovery |= recovery_point(&nal[1..]),
                _ => {}
            },
        }
    }
    None
}

/// Whether an H.264 SEI holds a recovery point message (D.1.8), as ffmpeg keys on one.
fn recovery_point(sei: &[u8]) -> bool {
    let mut r = Rbsp { b: sei, at: 0, zeros: 0 };
    loop {
        let Some(kind) = r.field() else { return false };
        let Some(size) = r.field() else { return false };
        if kind == 6 {
            return true;
        }
        for _ in 0..size {
            if r.next().is_none() {
                return false;
            }
        }
    }
}

/// The RBSP bytes of a NAL payload, emulation prevention bytes dropped.
struct Rbsp<'a> {
    b: &'a [u8],
    at: usize,
    zeros: u8,
}

impl Rbsp<'_> {
    fn next(&mut self) -> Option<u8> {
        let mut x = *self.b.get(self.at)?;
        self.at += 1;
        if self.zeros >= 2 && x == 3 {
            x = *self.b.get(self.at)?;
            self.at += 1;
        }
        self.zeros = if x == 0 { self.zeros.saturating_add(1) } else { 0 };
        Some(x)
    }

    fn field(&mut self) -> Option<u32> {
        let mut v = 0u32;
        loop {
            let b = self.next()?;
            v = v.saturating_add(u32::from(b));
            if b != 0xFF {
                return Some(v);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    // Test code.
    #![allow(clippy::disallowed_methods)]

    use super::*;

    fn prefixed(len: usize, nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for n in nals {
            out.extend_from_slice(&n.len().to_be_bytes()[8 - len..]);
            out.extend_from_slice(n);
        }
        out
    }

    const HEVC_VPS: &[u8] = &[0x40, 0x01, 0x0c];
    const HEVC_CRA: &[u8] = &[21 << 1, 0x01, 0xaf, 0x00];
    const HEVC_IDR: &[u8] = &[19 << 1, 0x01, 0xaf];
    const HEVC_TRAIL_R: &[u8] = &[1 << 1, 0x01, 0xd0];
    const HEVC_SEI: &[u8] = &[39 << 1, 0x01, 0x05, 0x01, 0x00, 0x80];
    const AVC_SPS: &[u8] = &[0x67, 0x64, 0x00, 0x1f];
    const AVC_IDR: &[u8] = &[0x65, 0x88, 0x84];
    const AVC_I: &[u8] = &[0x41, 0x9a, 0x00];
    // user data unregistered of 2 bytes, then a recovery point.
    const AVC_SEI_RECOVERY: &[u8] = &[0x06, 0x05, 0x02, 0xaa, 0xbb, 0x06, 0x01, 0xc4, 0x80];
    const AVC_SEI_OTHER: &[u8] = &[0x06, 0x05, 0x02, 0xaa, 0xbb, 0x80];

    #[test]
    fn hevc_irap_pictures_are_random_access_and_trail_pictures_are_not() {
        for (nals, want) in [
            (&[HEVC_VPS, HEVC_SEI, HEVC_CRA][..], Some(true)),
            (&[HEVC_IDR][..], Some(true)),
            (&[HEVC_SEI, HEVC_TRAIL_R][..], Some(false)),
            (&[HEVC_VPS, HEVC_SEI][..], None),
        ] {
            assert_eq!(random_access(NalSyntax::Hevc, 4, &prefixed(4, nals)), want);
        }
        let bla = [16u8 << 1, 0x01, 0x00];
        assert_eq!(random_access(NalSyntax::Hevc, 2, &prefixed(2, &[&bla])), Some(true));
    }

    #[test]
    fn avc_idr_and_recovery_point_pictures_are_random_access() {
        let at = |nals: &[&[u8]]| random_access(NalSyntax::Avc, 4, &prefixed(4, nals));
        assert_eq!(at(&[AVC_SPS, AVC_IDR]), Some(true));
        assert_eq!(at(&[AVC_I]), Some(false), "a non-IDR I slice alone");
        assert_eq!(at(&[AVC_SEI_RECOVERY, AVC_I]), Some(true));
        assert_eq!(at(&[AVC_SEI_OTHER, AVC_I]), Some(false));
        assert_eq!(at(&[AVC_SPS]), None);
    }

    /// A length of 257 to 511 opens as a start code does, and stray octets behind the last unit
    /// had the lengths given up, so the low octet of a P picture's length read as an IDR.
    #[test]
    fn stray_octets_do_not_turn_lengths_into_start_codes() {
        let mut inter = [0x9a; 0x125];
        inter[0] = 0x41;
        let mut sample = prefixed(4, &[&inter]);
        assert!(sample.starts_with(&[0, 0, 1, 0x25]));
        for stray in 0..4 {
            assert_eq!(random_access(NalSyntax::Avc, 4, &sample), Some(false), "{stray}");
            sample.push(0);
        }
        // the same octets on a track of start codes are an IDR
        assert_eq!(random_access(NalSyntax::Avc, 0, &sample), Some(true));
        let annex_b = [&[0, 0, 0, 1][..], AVC_SPS, &[0, 0, 1], AVC_IDR].concat();
        assert_eq!(random_access(NalSyntax::Avc, 4, &annex_b), Some(true), "Annex B all the same");
    }

    #[test]
    fn an_open_point_is_one_whose_leading_pictures_may_refer_before_it() {
        let open = |syntax, nals: &[&[u8]]| is_open(syntax, 4, &prefixed(4, nals));
        assert!(open(NalSyntax::Hevc, &[HEVC_VPS, HEVC_SEI, HEVC_CRA]));
        assert!(!open(NalSyntax::Hevc, &[HEVC_IDR]));
        assert!(open(NalSyntax::Avc, &[AVC_SEI_RECOVERY, AVC_I]));
        assert!(!open(NalSyntax::Avc, &[AVC_SPS, AVC_IDR]));
        assert!(!open(NalSyntax::Avc, &[AVC_SPS]), "no picture");
        let leads = |kind: u8| leads_open(NalSyntax::Hevc, 4, &prefixed(4, &[&[kind << 1, 1, 0]]));
        assert_eq!([6, 7, 8, 9, 1].map(leads), [false, false, true, true, false]);
    }

    #[test]
    fn a_picture_is_intra_when_all_its_slices_are() {
        let intra = |nals: &[&[u8]]| is_intra(NalSyntax::Avc, 4, &prefixed(4, nals));
        // first_mb 0, slice_type 7 or 2 of an I, 5 or 0 of a P
        let (all_i, one_i, all_p, one_p) =
            (&[0x41, 0x88], &[0x41, 0xB0], &[0x41, 0x9A], &[1, 0xE0]);
        assert!(intra(&[AVC_SEI_OTHER, all_i]) && intra(&[all_i, one_i]));
        assert!(!intra(&[all_p]) && !intra(&[one_p]));
        // first_mb 1
        let next_p = &[1, 0x50];
        assert!(!intra(&[one_i, next_p]), "one slice refers to another picture");
        assert!(intra(&[one_i, one_p]), "a second field refers to the first");
        assert!(!intra(&[one_i, next_p, one_p]) && !intra(&[one_p, one_i]));
        assert!(!intra(&[AVC_SPS]), "no picture");
        assert!(!intra(&[&[0x41]]), "a header cut short");
        assert!(!is_intra(NalSyntax::Hevc, 4, &prefixed(4, &[HEVC_TRAIL_R])));
    }

    #[test]
    fn an_sei_size_counts_rbsp_bytes_past_emulation_prevention() {
        // a 3 byte payload of 00 00 00 written 00 00 03 00, then the recovery point.
        let sei = [0x06, 0x05, 0x03, 0x00, 0x00, 0x03, 0x00, 0x06, 0x01, 0x84, 0x80];
        assert_eq!(random_access(NalSyntax::Avc, 4, &prefixed(4, &[&sei, AVC_I])), Some(true));
    }

    #[test]
    fn annex_b_samples_are_read_when_the_lengths_do_not_tile() {
        let mut s = vec![0, 0, 0, 1];
        s.extend_from_slice(HEVC_VPS);
        s.extend_from_slice(&[0, 0, 1]);
        s.extend_from_slice(HEVC_CRA);
        assert_eq!(random_access(NalSyntax::Hevc, 4, &s), Some(true));
    }

    #[test]
    fn unreadable_samples_are_unknown() {
        assert_eq!(random_access(NalSyntax::Hevc, 4, &[]), None);
        assert_eq!(random_access(NalSyntax::Hevc, 4, &[0, 0, 0, 9, 0x26]), None);
        assert_eq!(random_access(NalSyntax::Avc, 4, &prefixed(4, &[&[0xe5, 0x00]])), None);
        assert_eq!(random_access(NalSyntax::Avc, 0, &prefixed(4, &[AVC_IDR])), None);
    }

    #[test]
    fn the_length_size_comes_from_the_configuration_record() {
        let mut avcc = [0u8; 7];
        avcc[4] = 0xfd;
        assert_eq!(length_size(NalSyntax::Avc, &avcc), 2);
        let mut hvcc = [0u8; 23];
        hvcc[21] = 0x0f;
        assert_eq!(length_size(NalSyntax::Hevc, &hvcc), 4);
        assert_eq!(length_size(NalSyntax::Hevc, &[]), 4);
    }
}
