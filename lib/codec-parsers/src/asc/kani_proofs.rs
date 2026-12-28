use super::*;

#[kani::proof]
#[kani::unwind(26)]
fn asc_bits_left_never_underflows() {
    let data_buf: [u8; 4] = kani::any();
    let data_len: usize = kani::any();
    kani::assume(data_len <= data_buf.len());
    let total_bits = data_len * 8;

    let mut reader = Bits::new(&data_buf[..data_len]);
    let mut saw_some = false;
    let mut saw_none = false;

    let widths: [u32; 3] = kani::any();
    let mut step = 0usize;
    while step < widths.len() {
        let width = widths[step];
        kani::assume(width <= 24);
        let before_at = reader.pos();
        let before_left = reader.left();
        assert!(before_at + before_left == total_bits);

        let value = reader.u(width);
        if before_left < width as usize {
            assert!(value.is_none());
            assert!(reader.pos() == before_at);
            assert!(reader.left() == before_left);
            saw_none = true;
        } else {
            let bits = value.unwrap();
            assert!(bits < (1u32 << width));
            assert!(reader.pos() == before_at + width as usize);
            assert!(reader.left() == before_left - width as usize);
            saw_some = true;
        }
        step += 1;
    }

    kani::cover!(saw_some && reader.left() == 0 && total_bits > 0, "exact drain to zero bits");
    kani::cover!(saw_some && saw_none, "successful read followed by overrun");
    kani::cover!(total_bits == 0 && saw_none, "empty buffer read");
}

#[kani::proof]
#[kani::unwind(2)]
fn asc_channels_matches_spec() {
    let config: u8 = kani::any();
    let ps: bool = kani::any();
    let asc =
        Asc { object: 2, rate: 48_000, config, out_rate: 48_000, sbr: ps, ps, short_frame: false };

    let channels = asc.channels();
    assert!(channels != Some(0));

    let expected = match config {
        1 if ps => Some(2),
        1..=6 => Some(u32::from(config)),
        7 | 12 | 14 => Some(8),
        11 => Some(7),
        13 => Some(24),
        _ => None,
    };
    assert!(channels == expected);

    kani::cover!(channels.is_none(), "unmapped channel config");
    kani::cover!(channels == Some(1), "mono");
    kani::cover!(config == 1 && ps && channels == Some(2), "parametric stereo doubles mono");
    kani::cover!(channels == Some(6), "5.1 surround");
    kani::cover!(channels == Some(7), "config 11 seven channels");
    kani::cover!(channels == Some(8), "eight channels");
    kani::cover!(channels == Some(24), "config 13 twenty-four channels");
}

fn assert_common_invariants(asc: Asc, rate_index: u8) {
    assert!(asc.config < 16);
    assert!(asc.object <= 95 && asc.object != 31);
    assert!(asc.rate <= 0x00FF_FFFF);
    assert!(asc.out_rate <= 0x00FF_FFFF);
    assert!(asc.channels() != Some(0));
    if rate_index == 15 {
        assert!(asc.rate <= 0x00FF_FFFF);
    } else {
        assert!((rate_index as usize) < AAC_RATES.len());
        assert!(asc.rate == AAC_RATES[rate_index as usize]);
        assert!(asc.rate > 0);
    }
    if !asc.sbr {
        assert!(asc.out_rate == asc.rate);
    }
}

fn header_fields(slice: &[u8]) -> (Option<u8>, Option<u8>) {
    if slice.is_empty() {
        return (None, None);
    }
    let raw_obj = slice[0] >> 3;
    if raw_obj != 31 {
        let rate_idx =
            if slice.len() >= 2 { Some(((slice[0] & 0x07) << 1) | (slice[1] >> 7)) } else { None };
        (Some(raw_obj), rate_idx)
    } else if slice.len() >= 2 {
        let escaped_obj = 32 + (((slice[0] & 0x07) << 3) | (slice[1] >> 5));
        let rate_idx = Some((slice[1] >> 1) & 0x0F);
        (Some(escaped_obj), rate_idx)
    } else {
        (None, None)
    }
}

#[kani::proof]
#[kani::unwind(26)]
fn asc_parse_arbitrary_core_and_explicit_rate() {
    let asc_buf: [u8; 5] = kani::any();
    let asc_len: usize = kani::any();
    kani::assume(asc_len <= asc_buf.len());
    let slice = &asc_buf[..asc_len];

    let parsed = parse(slice);
    let (initial_obj, rate_index) = header_fields(slice);

    if let Some(asc) = parsed {
        assert_common_invariants(asc, rate_index.unwrap());
    }

    kani::cover!(parsed.is_none(), "invalid or truncated asc rejected");
    kani::cover!(
        parsed.is_some_and(|asc| !asc.sbr && asc.short_frame),
        "plain ga config short frame"
    );
    kani::cover!(
        parsed.is_some_and(|asc| !asc.sbr && !asc.short_frame),
        "plain ga config standard frame"
    );
    kani::cover!(parsed.is_some_and(|asc| asc.object >= 32), "escaped audio object type");
    kani::cover!(
        parsed.is_some_and(|asc| rate_index == Some(15) && asc.rate > 0),
        "explicit 24-bit sampling rate"
    );
    kani::cover!(
        initial_obj == Some(5) && parsed.is_some_and(|asc| asc.sbr && !asc.ps),
        "hierarchical sbr"
    );
    kani::cover!(
        initial_obj == Some(29) && parsed.is_some_and(|asc| asc.sbr && asc.ps),
        "hierarchical ps"
    );
    kani::cover!(
        parsed.is_some_and(|asc| asc.config == 0 && asc.channels().is_none()),
        "program config element channel config"
    );
}

#[kani::proof]
#[kani::unwind(18)]
fn asc_parse_ga_config_and_hierarchical_branches() {
    let asc_buf: [u8; 6] = kani::any();
    let asc_len: usize = kani::any();
    kani::assume(asc_len >= 2 && asc_len <= asc_buf.len());
    let slice = &asc_buf[..asc_len];

    // Exclude 24-bit explicit frequencies so every Bits::u reads at most 16 bits.
    let raw_obj = slice[0] >> 3;
    kani::assume(raw_obj != 31);
    let first_rate = ((slice[0] & 0x07) << 1) | (slice[1] >> 7);
    kani::assume(first_rate != 15);
    if raw_obj == 5 || raw_obj == 29 {
        // Extension sampling frequency index sits at bits 13..17.
        if asc_len >= 3 {
            let ext_rate = ((slice[1] & 0x07) << 1) | (slice[2] >> 7);
            kani::assume(ext_rate != 15);
        }
    }

    let parsed = parse(slice);
    if let Some(asc) = parsed {
        assert_common_invariants(asc, first_rate);
    }

    let is_hierarchical = raw_obj == 5 || raw_obj == 29;
    let depends_on_core = asc_len >= 2 && (slice[1] & 0x02) != 0;
    let extension_flag = asc_len >= 2 && (slice[1] & 0x01) != 0;

    kani::cover!(
        !is_hierarchical && parsed.is_some_and(|asc| asc.object == 2 && depends_on_core),
        "ga config depends on core coder"
    );
    kani::cover!(
        !is_hierarchical && parsed.is_some_and(|asc| asc.object == 22 && extension_flag),
        "ga config bsac object 22 extension"
    );
    kani::cover!(
        !is_hierarchical && parsed.is_some_and(|asc| asc.object == 20 && extension_flag),
        "ga config object 20 layer and extension"
    );
    kani::cover!(
        is_hierarchical && parsed.is_some_and(|asc| asc.object == 22 && asc.sbr),
        "hierarchical sbr wrapping bsac object 22"
    );
    kani::cover!(
        is_hierarchical && parsed.is_some_and(|asc| asc.sbr && asc.ps && asc.short_frame),
        "hierarchical ps with short frame ga config"
    );
}

#[kani::proof]
#[kani::unwind(13)]
fn asc_parse_sync_extension_sbr_and_ps() {
    let asc_buf: [u8; 7] = kani::any();
    let asc_len: usize = kani::any();
    kani::assume(asc_len >= 5 && asc_len <= asc_buf.len());
    let slice = &asc_buf[..asc_len];

    // Plain 5-bit general audio core (1..=4), table rate, non-zero config, 3-bit GA config.
    let raw_obj = slice[0] >> 3;
    kani::assume((1..=4).contains(&raw_obj));
    let first_rate = ((slice[0] & 0x07) << 1) | (slice[1] >> 7);
    kani::assume(first_rate < 13);
    let config = (slice[1] >> 3) & 0x0F;
    kani::assume(config > 0);
    // dependsOnCoreCoder = 0, extensionFlag = 0 so GA config ends at bit 16.
    kani::assume((slice[1] & 0x03) == 0);
    // Avoid 24-bit explicit rate inside sync extension (bits 33..37).
    let ext_rate = (slice[4] >> 3) & 0x0F;
    kani::assume(ext_rate != 15);

    let parsed = parse(slice);
    assert!(parsed.is_some());
    let asc = parsed.unwrap();
    assert_common_invariants(asc, first_rate);

    kani::cover!(!asc.sbr && !asc.ps, "sync extension absent");
    kani::cover!(asc.sbr && !asc.ps, "sync extension sbr only");
    kani::cover!(asc.sbr && asc.ps, "sync extension sbr and ps");
    kani::cover!(
        asc.sbr && asc.ps && asc.config == 1 && asc.channels() == Some(2),
        "sync ps mono to stereo"
    );
}
