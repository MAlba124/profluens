//! The video codes AVI and Matroska's `V_MS/VFW/FOURCC` share, upper cased.

/// FFmpeg `riff.c` `ff_codec_bmp_tags` of AV_CODEC_ID_MPEG4, and DX40.
/// MP43, DIV3 and the like are MS-MPEG4 v3, which the MPEG-4 Part 2 decoder cannot take.
#[rustfmt::skip]
pub(crate) const MPEG4_TAGS: [[u8; 4]; 52] = [
    *b"FMP4", *b"DIVX", *b"DX50", *b"XVID", *b"MP4S", *b"M4S2", [4, 0, 0, 0], *b"ZMP4", *b"DIV1",
    *b"BLZ0", *b"MP4V", *b"UMP4", *b"WV1F", *b"SEDG", *b"RMP4", *b"3IV2", *b"WAWV", *b"FFDS",
    *b"FVFW", *b"DCOD", *b"MVXM", *b"PM4V", *b"SMP4", *b"DXGM", *b"VIDM", *b"M4T3", *b"GEOX",
    *b"G264", *b"HDX4", *b"DM4V", *b"DMK2", *b"DYM4", *b"DIGI", *b"EPHV", *b"EM4A", *b"M4CC",
    *b"SN40", *b"VSPX", *b"ULDX", *b"GEOV", *b"SIPP", *b"SM4V", *b"XVIX", *b"DREX", *b"QMP4",
    *b"PLV1", *b"GLV4", *b"GMP4", *b"MNM4", *b"GTM4", [4, 0, 0, 16], *b"DX40",
];

/// FFmpeg `riff.c` `ff_codec_bmp_tags` of AV_CODEC_ID_H264.
#[rustfmt::skip]
pub(crate) const H264_TAGS: [[u8; 4]; 12] = [
    *b"H264", *b"X264", *b"AVC1", *b"DAVC", *b"SMV2", *b"VSSH", *b"Q264", *b"V264", *b"GAVC",
    *b"UMSV", *b"TSHD", *b"INMC",
];
