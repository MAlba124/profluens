use super::*;

fn family_from_tag(tag: u8) -> Option<&'static str> {
    match tag % 5 {
        0 => None,
        1 => Some("h264/avcc"),
        2 => Some("h265/hvcc"),
        3 => Some("h265/annexb"),
        _ => Some("other"),
    }
}

#[kani::proof]
#[kani::unwind(16)]
fn prefixed_framing_transitions() {
    let is_lengths: bool = kani::any();
    let initial_size: u8 = kani::any();
    let initial_record: bool = kani::any();
    let framing = if is_lengths {
        Framing::Lengths { size: initial_size, record: initial_record }
    } else {
        Framing::AnnexB
    };

    assert!(framing.is_lengths() == is_lengths);

    let family_tag: u8 = kani::any();
    let family = family_from_tag(family_tag);
    let from_family = Framing::of(family);
    let expected_lengths = matches!(family, Some("h264/avcc" | "h265/hvcc"));
    assert!(from_family.is_lengths() == expected_lengths);
    if expected_lengths {
        assert!(from_family == Framing::Lengths { size: 4, record: true });
    } else {
        assert!(from_family == Framing::AnnexB);
    }

    let turned = framing.turned(family);
    match (framing, expected_lengths) {
        (Framing::Lengths { size, .. }, true) => {
            assert!(turned == Framing::Lengths { size, record: true });
        }
        (_, true) => {
            assert!(turned == Framing::Lengths { size: 4, record: true });
        }
        (_, false) => {
            assert!(turned == Framing::AnnexB);
        }
    }

    let parsed_size: Option<u8> = kani::any();
    let after_record = framing.past_record(parsed_size);
    match framing {
        Framing::AnnexB => {
            assert!(after_record == Framing::AnnexB);
        }
        Framing::Lengths { size: old_size, .. } => {
            let expected_size = parsed_size.unwrap_or(old_size);
            assert!(after_record == Framing::Lengths { size: expected_size, record: false });
        }
    }

    kani::cover!(!is_lengths && expected_lengths, "annexb turned to lengths");
    kani::cover!(
        is_lengths && expected_lengths && initial_size != 4,
        "lengths turned preserves existing size"
    );
    kani::cover!(is_lengths && !expected_lengths, "lengths turned to annexb");
    kani::cover!(is_lengths && parsed_size.is_some(), "past_record applies parsed size");
    kani::cover!(is_lengths && parsed_size.is_none(), "past_record keeps previous size");
}

#[kani::proof]
#[kani::unwind(10)]
fn prefixed_for_each_bounds_and_progress() {
    let sample_buf: [u8; 8] = kani::any();
    let sample_len: usize = kani::any();
    kani::assume(sample_len <= sample_buf.len());
    let length_size: u8 = kani::any();
    let valid_length_size = (1..=4).contains(&length_size);

    let mut prev_end = 0usize;
    let mut unit_count = 0usize;
    let mut saw_empty_unit = false;
    let mut saw_nonempty_unit = false;

    for_each(&sample_buf[..sample_len], length_size, |start, end| {
        assert!(valid_length_size);
        assert!(start == prev_end + usize::from(length_size));
        assert!(start > prev_end);
        assert!(start <= end);
        assert!(end <= sample_len);
        if start == end {
            saw_empty_unit = true;
        } else {
            saw_nonempty_unit = true;
        }
        prev_end = end;
        unit_count += 1;
    });

    if !valid_length_size {
        assert!(unit_count == 0);
    }
    assert!(unit_count <= sample_len);

    kani::cover!(!valid_length_size && sample_len > 0, "invalid length_size yields nothing");
    kani::cover!(unit_count >= 2, "multiple units yielded");
    kani::cover!(saw_empty_unit, "empty unit yielded");
    kani::cover!(saw_nonempty_unit, "nonempty unit yielded");
    kani::cover!(
        valid_length_size && unit_count >= 1 && prev_end < sample_len,
        "truncated tail stops walk"
    );
    kani::cover!(length_size == 4 && unit_count >= 1, "four-byte length prefix");
}

#[kani::proof]
#[kani::unwind(10)]
fn prefixed_avcc_bounds_and_length_size() {
    let record_buf: [u8; 16] = kani::any();
    let record_len: usize = kani::any();
    kani::assume(record_len <= record_buf.len());

    let mut prev_end = 0usize;
    let mut unit_count = 0usize;

    let result = avcc(&record_buf[..record_len], |start, end| {
        assert!(start >= prev_end + 2);
        assert!(start <= end);
        assert!(end <= record_len);
        prev_end = end;
        unit_count += 1;
    });

    if let Some(length_size) = result {
        assert!((1..=4).contains(&length_size));
        assert!(record_len >= 7);
        assert!(record_buf[0] == 1);
    }

    kani::cover!(result.is_none() && unit_count == 0, "rejected avcc");
    kani::cover!(result.is_none() && unit_count >= 1, "truncated avcc after partial yield");
    kani::cover!(result.is_some() && unit_count == 0, "valid avcc with no sets");
    kani::cover!(result.is_some() && unit_count >= 2, "valid avcc with multiple sets");
}

#[kani::proof]
#[kani::unwind(8)]
fn prefixed_hvcc_bounds_and_length_size() {
    let record_buf: [u8; 34] = kani::any();
    let record_len: usize = kani::any();
    kani::assume(record_len <= record_buf.len());

    let mut prev_end = 0usize;
    let mut unit_count = 0usize;

    let result = hvcc(&record_buf[..record_len], |start, end| {
        assert!(start >= prev_end + 2);
        assert!(start <= end);
        assert!(end <= record_len);
        prev_end = end;
        unit_count += 1;
    });

    if let Some(length_size) = result {
        assert!((1..=4).contains(&length_size));
        assert!(record_len >= 23);
        assert!(record_buf[0] == 1);
    }

    kani::cover!(result.is_none() && unit_count == 0, "rejected hvcc");
    kani::cover!(result.is_none() && unit_count >= 1, "truncated hvcc after partial yield");
    kani::cover!(result.is_some() && unit_count == 0, "valid hvcc with no units");
    kani::cover!(result.is_some() && unit_count >= 2, "valid hvcc with multiple units");
    kani::cover!(
        result.is_some() && record_len >= 23 && record_buf[22] >= 2 && unit_count >= 2,
        "valid hvcc across multiple arrays"
    );
}
