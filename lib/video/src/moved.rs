//! The header modules that moved to `pf_nal`, at their old paths for one release.

pub mod annexb {
    #[deprecated(note = "moved to pf_nal::annexb::H264_EOS")]
    pub const H264_EOS: [u8; 5] = pf_nal::annexb::H264_EOS;
    #[deprecated(note = "moved to pf_nal::annexb::HEVC_EOS")]
    pub const HEVC_EOS: [u8; 6] = pf_nal::annexb::HEVC_EOS;

    #[deprecated(note = "moved to pf_nal::annexb::Nals")]
    pub type Nals<'a> = pf_nal::annexb::Nals<'a>;

    #[deprecated(note = "moved to pf_nal::annexb::nals")]
    #[inline]
    pub fn nals(unit: &[u8]) -> pf_nal::annexb::Nals<'_> {
        pf_nal::annexb::nals(unit)
    }
}

pub mod bits {
    #[deprecated(note = "moved to pf_nal::bits::BitReader")]
    pub type BitReader<'a> = pf_nal::bits::BitReader<'a>;
    #[deprecated(note = "moved to pf_nal::bits::BitWriter")]
    pub type BitWriter = pf_nal::bits::BitWriter;

    #[deprecated(note = "moved to pf_nal::bits::de_emulate")]
    #[inline]
    pub fn de_emulate(body: &[u8], out: &mut [u8]) -> usize {
        pf_nal::bits::de_emulate(body, out)
    }

    #[deprecated(note = "moved to pf_nal::bits::push_ebsp")]
    #[inline]
    pub fn push_ebsp(rbsp: &[u8], out: &mut Vec<u8>) {
        pf_nal::bits::push_ebsp(rbsp, out)
    }

    #[deprecated(note = "moved to pf_nal::bits::annexb_nal")]
    #[inline]
    pub fn annexb_nal(header: &[u8], rbsp: &[u8]) -> Vec<u8> {
        pf_nal::bits::annexb_nal(header, rbsp)
    }
}

pub mod fixed {
    #[deprecated(note = "moved to pf_nal::fixed::FixedList")]
    pub type FixedList<T, const N: usize> = pf_nal::fixed::FixedList<T, N>;
}

pub mod level {
    #[deprecated(note = "moved to pf_nal::level::h264")]
    #[inline]
    pub fn h264(mbs_w: u32, mbs_h: u32, fps: (u32, u32)) -> u8 {
        pf_nal::level::h264(mbs_w, mbs_h, fps)
    }

    #[deprecated(note = "moved to pf_nal::level::h264_dpb_mbs")]
    #[inline]
    pub fn h264_dpb_mbs(idc: u8) -> u32 {
        pf_nal::level::h264_dpb_mbs(idc)
    }

    #[deprecated(note = "moved to pf_nal::level::hevc")]
    #[inline]
    pub fn hevc(coded_w: u32, coded_h: u32, fps: (u32, u32)) -> u8 {
        pf_nal::level::hevc(coded_w, coded_h, fps)
    }
}

pub mod prefixed {
    #[deprecated(note = "moved to pf_nal::prefixed::Framing")]
    pub type Framing = pf_nal::prefixed::Framing;

    #[deprecated(note = "moved to pf_nal::prefixed::for_each")]
    #[inline]
    pub fn for_each(sample: &[u8], length_size: u8, f: impl FnMut(usize, usize)) {
        pf_nal::prefixed::for_each(sample, length_size, f)
    }

    #[deprecated(note = "moved to pf_nal::prefixed::avcc")]
    #[inline]
    pub fn avcc(record: &[u8], f: impl FnMut(usize, usize)) -> Option<u8> {
        pf_nal::prefixed::avcc(record, f)
    }

    #[deprecated(note = "moved to pf_nal::prefixed::hvcc")]
    #[inline]
    pub fn hvcc(record: &[u8], f: impl FnMut(usize, usize)) -> Option<u8> {
        pf_nal::prefixed::hvcc(record, f)
    }
}

pub mod rap {
    #[deprecated(note = "moved to pf_nal::rap::NalSyntax")]
    pub type NalSyntax = pf_nal::rap::NalSyntax;

    #[deprecated(note = "moved to pf_nal::rap::length_size")]
    #[inline]
    pub fn length_size(syntax: pf_nal::rap::NalSyntax, config: &[u8]) -> u8 {
        pf_nal::rap::length_size(syntax, config)
    }

    #[deprecated(note = "moved to pf_nal::rap::random_access")]
    #[inline]
    pub fn random_access(
        syntax: pf_nal::rap::NalSyntax,
        len_size: u8,
        sample: &[u8],
    ) -> Option<bool> {
        pf_nal::rap::random_access(syntax, len_size, sample)
    }
}
