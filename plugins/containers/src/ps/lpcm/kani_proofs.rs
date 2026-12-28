use super::*;

fn le_bytes_3(value: u32) -> [u8; 3] {
    [(value & 0xFF) as u8, ((value >> 8) & 0xFF) as u8, ((value >> 16) & 0xFF) as u8]
}

fn expected_20(src: &[u8], per_group: usize, sample_idx: usize) -> [u8; 3] {
    let high = (u32::from(src[2 * sample_idx]) << 8) | u32::from(src[2 * sample_idx + 1]);
    let packed = src[2 * per_group + sample_idx / 2];
    let nibble = if sample_idx % 2 == 0 { packed >> 4 } else { packed & 0x0F };
    le_bytes_3((high << 8) | (u32::from(nibble) << 4))
}

fn expected_24(src: &[u8], per_group: usize, sample_idx: usize) -> [u8; 3] {
    let high = (u32::from(src[2 * sample_idx]) << 8) | u32::from(src[2 * sample_idx + 1]);
    le_bytes_3((high << 8) | u32::from(src[2 * per_group + sample_idx]))
}

/// Every quantization, rate, and channel byte decodes to its DVD field values.
#[kani::proof]
fn header_fields_match_the_dvd_layout() {
    let raw: u8 = kani::any();
    let header = [0u8, raw, 0u8];
    match Lpcm::parse(&header) {
        Ok(parsed) => {
            assert_ne!(raw >> 6, 3);
            let bits: u8 = match raw >> 6 {
                0 => 16,
                1 => 20,
                _ => 24,
            };
            let rate: u32 = match (raw >> 4) & 3 {
                0 => 48_000,
                1 => 96_000,
                2 => 44_100,
                _ => 32_000,
            };
            let channels = (raw & 7) + 1;
            assert_eq!(parsed.bits, bits);
            assert_eq!(parsed.rate, rate);
            assert_eq!(parsed.channels, channels);
            assert_eq!(parsed.width(), if bits == 16 { 2usize } else { 3usize });
            assert_eq!(parsed.sample(), if bits == 16 { "s16" } else { "s24" });
        }
        Err(err) => {
            assert_eq!(err, LpcmError::Depth);
            assert_eq!(raw >> 6, 3);
        }
    }
}

/// Every parseable format has whole frames and sample groups fitting within BLOCK_MAX.
#[kani::proof]
#[kani::unwind(12)]
fn block_geometry_is_whole_and_bounded() {
    for bits in [16u8, 20, 24] {
        for channels in 1..=8u8 {
            let format = Lpcm { rate: 48_000, channels, bits };
            let (block_in, block_out) = format.block();
            assert!(block_in > 0 && block_out > 0);
            assert!(block_in <= BLOCK_MAX && block_out <= BLOCK_MAX);

            let width = if bits == 16 { 2 } else { 3 };
            assert_eq!(block_out % width, 0);
            let samples = block_out / width;
            assert_eq!(samples % usize::from(channels), 0);

            if bits == 16 {
                assert_eq!(block_in, 2 * samples);
                assert_eq!(block_out, 2 * samples);
            } else {
                let per_group = if channels == 1 { 2 } else { 4 };
                assert_eq!(samples % per_group, 0);
                let group_in = per_group * usize::from(bits) / 8;
                assert_eq!(block_in, (samples / per_group) * group_in);
                assert_eq!(block_out, 3 * samples);
            }
        }
    }
}

/// 16-bit big-endian input swaps to little-endian and partial blocks leave output untouched.
#[kani::proof]
#[kani::unwind(40)]
fn sixteen_bit_conversion_swaps_and_waits_for_a_whole_block() {
    let src: [u8; 18] = kani::any();
    let mut dst = [0xA5u8; 18];

    for channels in 1..=8u8 {
        let format = Lpcm { rate: 48_000, channels, bits: 16 };
        let count = usize::from(channels);
        let block_in = 2 * count;

        for byte in &mut dst {
            *byte = 0xA5;
        }
        let (used, written) = format.convert(&src[..block_in + 1], &mut dst);
        assert_eq!((used, written), (block_in, block_in));
        for sample_idx in 0..count {
            let value = u16::from_be_bytes([src[2 * sample_idx], src[2 * sample_idx + 1]]);
            let expected = value.to_le_bytes();
            assert_eq!(dst[2 * sample_idx], expected[0]);
            assert_eq!(dst[2 * sample_idx + 1], expected[1]);
        }
        for tail_idx in block_in..dst.len() {
            assert_eq!(dst[tail_idx], 0xA5);
        }

        for byte in &mut dst {
            *byte = 0xA5;
        }
        let (used, written) = format.convert(&src[..block_in - 1], &mut dst);
        assert_eq!((used, written), (0, 0));
        for byte in &dst {
            assert_eq!(*byte, 0xA5);
        }
    }
}

/// 20-bit sample groups convert to packed s24 with zero low nibbles across block boundaries.
#[kani::proof]
#[kani::unwind(40)]
fn twenty_bit_groups_convert_to_s24_with_zero_low_nibbles() {
    let src: [u8; 20] = kani::any();

    let mono = Lpcm { rate: 48_000, channels: 1, bits: 20 };
    let mut dst = [0xA5u8; 26];
    let (used, written) = mono.convert(&src, &mut dst);
    assert_eq!((used, written), (20, 24));
    for group_idx in 0..4usize {
        for sample_idx in 0..2usize {
            let expected = expected_20(&src[group_idx * 5..group_idx * 5 + 5], 2, sample_idx);
            let out_at = 3 * (group_idx * 2 + sample_idx);
            assert_eq!(dst[out_at], expected[0]);
            assert_eq!(dst[out_at + 1], expected[1]);
            assert_eq!(dst[out_at + 2], expected[2]);
            assert_eq!(dst[out_at] & 0x0F, 0);
        }
    }
    assert_eq!(dst[24], 0xA5);
    assert_eq!(dst[25], 0xA5);

    let mut partial = [0xA5u8; 26];
    let (used, written) = mono.convert(&src[..9], &mut partial);
    assert_eq!((used, written), (0, 0));
    for byte in &partial {
        assert_eq!(*byte, 0xA5);
    }

    let mut small = [0xA5u8; 11];
    let (used, written) = mono.convert(&src, &mut small);
    assert_eq!((used, written), (0, 0));
    for byte in &small {
        assert_eq!(*byte, 0xA5);
    }

    let stereo = Lpcm { rate: 48_000, channels: 2, bits: 20 };
    let mut stereo_dst = [0u8; 12];
    let (used, written) = stereo.convert(&src[..10], &mut stereo_dst);
    assert_eq!((used, written), (10, 12));
    for sample_idx in 0..4usize {
        let expected = expected_20(&src[..10], 4, sample_idx);
        assert_eq!(stereo_dst[3 * sample_idx], expected[0]);
        assert_eq!(stereo_dst[3 * sample_idx + 1], expected[1]);
        assert_eq!(stereo_dst[3 * sample_idx + 2], expected[2]);
        assert_eq!(stereo_dst[3 * sample_idx] & 0x0F, 0);
    }
}

/// 24-bit sample groups convert to packed little-endian s24 across block boundaries.
#[kani::proof]
#[kani::unwind(40)]
fn twenty_four_bit_groups_convert_to_little_endian_s24() {
    let src: [u8; 24] = kani::any();

    let mono = Lpcm { rate: 48_000, channels: 1, bits: 24 };
    let mut dst = [0xA5u8; 26];
    let (used, written) = mono.convert(&src, &mut dst);
    assert_eq!((used, written), (24, 24));
    for group_idx in 0..4usize {
        for sample_idx in 0..2usize {
            let expected = expected_24(&src[group_idx * 6..group_idx * 6 + 6], 2, sample_idx);
            let out_at = 3 * (group_idx * 2 + sample_idx);
            assert_eq!(dst[out_at], expected[0]);
            assert_eq!(dst[out_at + 1], expected[1]);
            assert_eq!(dst[out_at + 2], expected[2]);
        }
    }
    assert_eq!(dst[24], 0xA5);
    assert_eq!(dst[25], 0xA5);

    let mut partial = [0xA5u8; 26];
    let (used, written) = mono.convert(&src[..11], &mut partial);
    assert_eq!((used, written), (0, 0));
    for byte in &partial {
        assert_eq!(*byte, 0xA5);
    }

    let mut small = [0xA5u8; 11];
    let (used, written) = mono.convert(&src, &mut small);
    assert_eq!((used, written), (0, 0));
    for byte in &small {
        assert_eq!(*byte, 0xA5);
    }

    let stereo = Lpcm { rate: 48_000, channels: 2, bits: 24 };
    let mut stereo_dst = [0u8; 12];
    let (used, written) = stereo.convert(&src[..12], &mut stereo_dst);
    assert_eq!((used, written), (12, 12));
    for sample_idx in 0..4usize {
        let expected = expected_24(&src[..12], 4, sample_idx);
        assert_eq!(stereo_dst[3 * sample_idx], expected[0]);
        assert_eq!(stereo_dst[3 * sample_idx + 1], expected[1]);
        assert_eq!(stereo_dst[3 * sample_idx + 2], expected[2]);
    }
}
