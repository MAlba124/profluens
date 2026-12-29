//! What the start codes of MPEG-1, MPEG-2 and MPEG-4 Part 2 video say of a unit.

use crate::annexb::start_codes;

/// Whether the first picture of a unit is intra coded, `None` without a picture header. MPEG-1 and
/// MPEG-2 picture_coding_type 1 (ISO/IEC 13818-2 6.3.9 and Table 6-12), MPEG-4 Part 2
/// vop_coding_type 0 (ISO/IEC 14496-2 6.3.5). Headers ahead of it hold no start code emulation.
pub fn starts_intra(unit: &[u8], mpeg4: bool) -> Option<bool> {
    for code in start_codes(unit) {
        let at = code + 3;
        match (mpeg4, *unit.get(at)?) {
            // Ten bits of temporal_reference, then the three of the type.
            (false, 0x00) => return Some((unit.get(at + 2)? >> 3) & 7 == 1),
            (true, 0xB6) => return Some(unit.get(at + 1)? >> 6 == 0),
            _ => {}
        }
    }
    None
}

/// Whether a unit's sequence header is MPEG-1's, `None` without one or the start code behind it.
/// MPEG-2 follows it with a sequence extension (ISO/IEC 13818-2 6.2.2, Table 6-2 id 1), MPEG-1
/// never does. Stream type 0x02 carries either (H.222.0 Table 2-34).
pub fn sequence_is_mpeg1(unit: &[u8]) -> Option<bool> {
    let mut codes = start_codes(unit).map(|code| code + 3);
    codes.find(|&at| unit.get(at) == Some(&0xB3))?;
    let next = codes.next()?;
    Some(!(*unit.get(next)? == 0xB5 && unit.get(next + 1)? >> 4 == 1))
}

/// Whether the code byte of a start code names a VOL (ISO/IEC 14496-2 Table 6-3).
fn is_vol(code: u8) -> bool {
    (0x20..=0x2F).contains(&code)
}

/// The MPEG-4 Part 2 configuration at the front of `chunk`, its bytes up to the first VOP start
/// code when a VOL comes before it, the whole chunk when no VOP follows, None without a VOL. XviD
/// files keep the VOL in the first key chunk only, a decode started elsewhere needs it as
/// extradata.
pub fn vol_prefix(chunk: &[u8]) -> Option<&[u8]> {
    let mut vol = false;
    for at in start_codes(chunk) {
        match chunk.get(at + 3) {
            Some(0xB6) => return vol.then(|| &chunk[..at]),
            Some(&code) => vol |= is_vol(code),
            None => break,
        }
    }
    vol.then_some(chunk)
}

/// The bytes behind the first VOL start code of `head`.
pub fn vol_body(head: &[u8]) -> Option<&[u8]> {
    let at = start_codes(head).find(|&at| head.get(at + 3).is_some_and(|&code| is_vol(code)))?;
    Some(&head[at + 4..])
}

/// Whether `unit` is an MPEG-4 Part 2 configuration alone, from its first octet the headers of
/// ISO/IEC 14496-2 6.2.2 and 6.2.3 through a VOL and no VOP behind. A damaged picture has the
/// start code of a VOL somewhere too.
pub fn is_vol_config(unit: &[u8]) -> bool {
    let mut codes = start_codes(unit).peekable();
    let mut from = 0;
    let vol = loop {
        let Some((at, &code)) = codes.next().and_then(|at| Some((at, unit.get(at + 3)?))) else {
            break false;
        };
        // a video object start code is all there is of its header
        if from <= at && unit[from..at].iter().any(|&octet| octet != 0) {
            break false;
        }
        match code {
            code if is_vol(code) => break true,
            0x00..=0x1F => from = at + 4,
            0xB0 | 0xB2 | 0xB5 => from = codes.peek().copied().unwrap_or(unit.len()),
            _ => break false,
        }
    };
    vol && codes.all(|at| unit.get(at + 3) != Some(&0xB6))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // test fixtures
mod tests {
    use super::*;

    #[test]
    fn the_first_picture_header_says_whether_a_decoder_can_start() {
        // Sequence header, GOP header, then an I, a P and a B picture header.
        let i =
            [0, 0, 1, 0xB3, 8, 6, 0, 0x13, 0, 0, 1, 0xB8, 0, 8, 0, 0, 0, 0, 1, 0, 0, 0x0F, 0xFF];
        assert_eq!(starts_intra(&i, false), Some(true));
        assert_eq!(starts_intra(&[0, 0, 1, 0, 0x01, 0x10, 0xFF], false), Some(false));
        assert_eq!(starts_intra(&[0, 0, 1, 0, 0x01, 0x18, 0xFF], false), Some(false));
        assert_eq!(starts_intra(&[0, 0, 1, 0xB3, 8, 6, 0, 0x13], false), None);
        assert_eq!(starts_intra(&[0, 0, 1, 0, 0x01], false), None, "cut short");
        // VOL ahead of an I-VOP, then a P-VOP and a B-VOP.
        let vol_i = [0, 0, 1, 0x20, 0, 0xC4, 0, 0, 1, 0xB6, 0x10, 0x60];
        assert_eq!(starts_intra(&vol_i, true), Some(true));
        assert_eq!(starts_intra(&[0, 0, 1, 0xB6, 0x50], true), Some(false));
        assert_eq!(starts_intra(&[0, 0, 1, 0xB6, 0x90], true), Some(false));
        assert_eq!(starts_intra(&i, true), None, "no VOP");
    }

    #[test]
    fn a_sequence_extension_tells_mpeg2_from_mpeg1() {
        let seq = [0, 0, 1, 0xB3, 0x14, 0, 0xF0, 0x13, 0xFF, 0xFF, 0xE0, 0x18];
        let ext = [0, 0, 1, 0xB5, 0x14, 0x8A];
        let gop = [0, 0, 1, 0xB8, 0, 8];
        assert_eq!(sequence_is_mpeg1(&[&seq[..], &ext].concat()), Some(false));
        assert_eq!(sequence_is_mpeg1(&[&gop[..], &seq, &gop].concat()), Some(true));
        assert_eq!(sequence_is_mpeg1(&seq), None, "cut");
        assert_eq!(sequence_is_mpeg1(&gop), None, "no sequence header");
        assert_eq!(sequence_is_mpeg1(&[&seq[..], &ext[..4]].concat()), None, "cut in the code");
    }

    #[test]
    fn a_configuration_is_headers_from_its_first_octet() {
        let vos = [0, 0, 1, 0xB0, 0xF5, 0, 0, 1, 0xB5, 0x09];
        let told = [0, 0, 1, 0xB2, b'x', 0, 0, 1, 0xB2, b'y'];
        let object = [0, 0, 1, 0x00];
        let vol = [0, 0, 1, 0x20, 0x00, 0xC4];
        let vop = [0, 0, 1, 0xB6, 0x10];
        let of = |parts: &[&[u8]]| is_vol_config(&parts.concat());
        assert!(of(&[&vol]) && of(&[&[0], &object, &vol]) && of(&[&object, &[0, 0], &vol]));
        assert!(of(&[&vos, &told, &object, &vol, &told]), "user data and a second object layer");
        assert!(of(&[&vos, &object, &vol, &object, &vol]));
        assert!(!of(&[&vos, &object, &vol, &vop]) && !of(&[&vos, &object]) && !of(&[]));
        assert!(!of(&[&[0, 0, 1]]) && !of(&[&vos, &[0, 0, 1]]), "a cut start code");
        // what damage leaves of a picture
        assert!(!of(&[&[0x66, 0x01], &vol]), "octets ahead of the first");
        assert!(!of(&[&object, &[0x21], &vol]), "octets in the object header");
        assert!(!of(&[&[0, 0, 1, 0xB7, 0x01], &vol]), "a slice ahead");
    }

    #[test]
    fn the_vol_prefix_runs_through_the_vol_up_to_the_vop() {
        let vos = [0, 0, 1, 0xB0, 0xF5, 0, 0, 1, 0xB5, 0x09];
        let vol = [0, 0, 1, 0x20, 0x08, 0x80];
        let vop = [0, 0, 1, 0xB6, 0x10, 0];
        let first = [vos.as_slice(), &vol, &vop].concat();
        assert_eq!(vol_prefix(&first), Some(&first[..16]));
        assert_eq!(vol_prefix(&[vol.as_slice(), &vop].concat()), Some(&vol[..]));
        assert_eq!(vol_prefix(&vol), Some(&vol[..]), "a VOL alone");
        assert_eq!(vol_prefix(&vop), None, "a VOP without its VOL");
        assert_eq!(vol_prefix(&[vos.as_slice(), &vop].concat()), None, "no VOL between");
        assert_eq!(vol_prefix(&[]), None);
        assert_eq!(vol_prefix(&[0, 0, 1]), None, "a cut start code");
    }
}
