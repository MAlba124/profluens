//! NAL units, parameter sets and records for tests. Outside semver.
#![allow(clippy::disallowed_methods)]

use crate::bits::push_ebsp;

pub use crate::bits::BitWriter;

pub const SPS: [u8; 9] = [0x67, 0x4d, 0x00, 0x28, 0xf4, 0x03, 0xc0, 0x11, 0x32];
pub const SPS_FIELDS_ALLOWED: [u8; 9] = [0x67, 0x4d, 0x00, 0x28, 0xf4, 0x03, 0xc0, 0x22, 0x24];
pub const PPS: [u8; 4] = [0x68, 0xce, 0x38, 0x80];
pub const PPS_NEXT: [u8; 4] = [0x68, 0xce, 0x3c, 0x80];
pub const IDR: [u8; 5] = [0x65, 0x88, 0x84, 0x21, 0xa0];
pub const REFERENCE: [u8; 4] = [0x41, 0x9a, 0x02, 0x10];
pub const UNREFERENCED: [u8; 4] = [0x01, 0x9e, 0x02, 0x10];
pub const X264_SPS: [u8; 24] = [
    0x67, 0x64, 0x00, 0x0a, 0xac, 0xd9, 0x44, 0x26, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00,
    0x00, 0x03, 0x00, 0xc8, 0x3c, 0x48, 0x96, 0x58,
];
pub const X264_SPS_NO_B_FRAMES: [u8; 24] = [
    0x67, 0x64, 0x00, 0x0a, 0xac, 0xb2, 0x08, 0x4d, 0x80, 0x88, 0x00, 0x00, 0x03, 0x00, 0x08, 0x00,
    0x00, 0x03, 0x01, 0x90, 0x78, 0x91, 0x32, 0x40,
];
pub const X264_PPS: [u8; 6] = [0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];
pub const X264_PPS_NEXT: [u8; 6] = [0x68, 0xeb, 0xe3, 0xcb, 0x32, 0xc0];
pub const HEVC_VPS: [u8; 23] = [
    0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x9e, 0x08, 0x00, 0x00,
    0x03, 0x00, 0x00, 0x1e, 0x92, 0x80, 0x90,
];
pub const HEVC_SPS: [u8; 43] = [
    0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x9e, 0x08, 0x00, 0x00, 0x03, 0x00, 0x00,
    0x1e, 0x90, 0x04, 0x10, 0x20, 0xb2, 0xc9, 0x52, 0x49, 0x95, 0xe0, 0x2d, 0xc0, 0x80, 0x80, 0x01,
    0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x19, 0x08,
];
pub const HEVC_SPS_TWO_LAYERS: [u8; 46] = [
    0x42, 0x01, 0x02, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x9e, 0x08, 0x00, 0x00, 0x03, 0x00, 0x00,
    0x1e, 0x00, 0x00, 0x90, 0x04, 0x10, 0x20, 0xb2, 0xc9, 0x44, 0x4a, 0x49, 0x32, 0xbc, 0x05, 0xb8,
    0x10, 0x10, 0x00, 0x20, 0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00, 0x03, 0x03, 0x21,
];
pub const HEVC_PPS: [u8; 8] = [0x44, 0x01, 0xc1, 0x72, 0x86, 0x0c, 0x42, 0x24];
pub const HEVC_IDR: [u8; 6] = [0x28, 0x01, 0xaf, 0x1d, 0x80, 0x31];
pub const HEVC_TRAIL_N_LAYER_0: [u8; 5] = [0x00, 0x01, 0xd0, 0x09, 0x7e];
pub const HEVC_TRAIL_N_LAYER_1: [u8; 5] = [0x00, 0x02, 0xd0, 0x09, 0x7e];
pub const HEVC_TRAIL_R: [u8; 5] = [0x02, 0x01, 0xd0, 0x09, 0x7e];

pub fn annexb(nals: &[&[u8]]) -> Vec<u8> {
    nals.iter().flat_map(|nal| [&[0, 0, 0, 1][..], nal].concat()).collect()
}

pub fn prefixed(length_size: u8, nals: &[&[u8]]) -> Vec<u8> {
    let width = usize::from(length_size);
    let len_bytes = |nal: &[u8]| (nal.len() as u32).to_be_bytes()[4 - width..].to_vec();
    nals.iter().flat_map(|nal| [&len_bytes(nal), *nal].concat()).collect()
}

pub fn avcc(length_size: u8, sps_sets: &[&[u8]], pps_sets: &[&[u8]]) -> Vec<u8> {
    let first = sps_sets[0];
    let mut rec = vec![
        1,
        first[1],
        first[2],
        first[3],
        0xfc | (length_size - 1),
        0xe0 | sps_sets.len() as u8,
    ];
    rec.extend(prefixed(2, sps_sets));
    rec.push(pps_sets.len() as u8);
    rec.extend(prefixed(2, pps_sets));
    rec
}

pub trait NalBits {
    fn put(&mut self, width: u32, value: u64);
    fn nal(self, header: &[u8]) -> Vec<u8>;
}

impl NalBits for BitWriter {
    fn put(&mut self, width: u32, value: u64) {
        self.u((value >> 32) as u32, width.saturating_sub(32));
        self.u(value as u32, width.min(32));
    }

    fn nal(mut self, header: &[u8]) -> Vec<u8> {
        self.rbsp_trailing_bits();
        let mut nal = header.to_vec();
        push_ebsp(self.as_bytes(), &mut nal);
        nal
    }
}

pub fn h264_pps(id: u32) -> Vec<u8> {
    let mut pps = BitWriter::default();
    pps.ue(id);
    pps.ue(0);
    pps.put(2, 0);
    pps.ue(0);
    pps.ue(0);
    pps.ue(0);
    pps.put(3, 0);
    pps.se(0);
    pps.se(0);
    pps.se(0);
    pps.put(3, 0b100);
    pps.nal(&[0x68])
}

pub fn hevc_pps(id: u32) -> Vec<u8> {
    let mut pps = BitWriter::default();
    pps.ue(id);
    pps.ue(0);
    pps.put(7, 0);
    pps.nal(&[0x44, 0x01])
}

pub fn hevc_sps(id: u32, sub_layers: &[(u32, u32)]) -> Vec<u8> {
    hevc_sps_sized(id, (64, 64), sub_layers)
}

pub fn hevc_sps_sized(id: u32, size: (u32, u32), sub_layers: &[(u32, u32)]) -> Vec<u8> {
    let mut sps = BitWriter::default();
    sps.put(4, 0);
    sps.put(3, sub_layers.len() as u64 - 1);
    sps.put(1, 1);
    sps.put(2 + 1, 0);
    sps.put(5, 1);
    sps.put(32, 0x6000_0000);
    sps.put(48, 0x9000_0000_0000);
    sps.put(8, 93);
    for _ in 1..sub_layers.len() {
        sps.put(2, 0);
    }
    if sub_layers.len() > 1 {
        sps.put(2 * (9 - sub_layers.len() as u32), 0);
    }
    sps.ue(id);
    sps.ue(1);
    sps.ue(size.0);
    sps.ue(size.1);
    sps.put(1, 0);
    sps.ue(0);
    sps.ue(0);
    sps.ue(4);
    sps.put(1, 1);
    for (buffering_minus1, reorder) in sub_layers {
        sps.ue(*buffering_minus1);
        sps.ue(*reorder);
        sps.ue(0);
    }
    sps.nal(&[0x42, 0x01])
}

pub const FIELD_IDR: u8 = 0x65;
pub const FIELD_REFERENCE: u8 = 0x41;
pub const FIELD_UNREFERENCED: u8 = 0x01;

pub fn field_sps(reorder: Option<u32>) -> Vec<u8> {
    let mut sps = BitWriter::default();
    sps.put(8, 66);
    sps.put(8, 0);
    sps.put(8, 30);
    sps.ue(0);
    sps.ue(0);
    sps.ue(0);
    sps.ue(2);
    sps.ue(2);
    sps.flag(false);
    sps.ue(3);
    sps.ue(1);
    sps.flag(false);
    sps.flag(false);
    sps.flag(true);
    sps.flag(false);
    sps.flag(reorder.is_some());
    if let Some(reorder) = reorder {
        (0..8).for_each(|_| sps.flag(false));
        sps.flag(true);
        sps.flag(true);
        [0, 0, 16, 16, reorder, 2].into_iter().for_each(|value| sps.ue(value));
    }
    sps.nal(&[0x67])
}

#[derive(Debug, Clone, Copy)]
pub enum Picture {
    Frame,
    Top,
    Bottom,
}

pub fn slice(header: u8, picture: Picture, frame_num: u64, resets: bool) -> Vec<u8> {
    let (idr, reference) = (header & 0x1f == 5, header & 0x60 != 0);
    let mut slice = BitWriter::default();
    slice.ue(0);
    slice.ue(if idr { 7 } else { 5 });
    slice.ue(0);
    slice.put(4, frame_num);
    slice.flag(!matches!(picture, Picture::Frame));
    if !matches!(picture, Picture::Frame) {
        slice.flag(matches!(picture, Picture::Bottom));
    }
    if idr {
        slice.ue(0);
    }
    slice.put(6, frame_num * 2);
    if !idr {
        slice.flag(false);
        slice.flag(false);
    }
    if reference && idr {
        slice.put(2, 0);
    }
    if reference && !idr {
        slice.flag(resets);
        if resets {
            slice.ue(5);
            slice.ue(0);
        }
    }
    slice.se(0);
    slice.put(16, 0xabcd);
    slice.nal(&[header])
}
