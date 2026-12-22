use super::*;

#[kani::proof]
fn pcr_to_90k_divides_exact_and_is_bounded() {
    let pcr: u64 = kani::any();
    let ticks = pcr_to_90k(pcr);

    assert!(ticks <= pcr);
    let scaled = ticks * 300;
    let rem = pcr - scaled;
    assert!(rem < 300);

    if pcr < PCR_MODULUS {
        assert!(ticks < TS_MODULUS);
    }

    assert!(pcr_to_90k(PCR_HZ) == TS_HZ);
    assert!(pcr_to_90k(PCR_MODULUS - 1) == TS_MODULUS - 1);

    kani::cover!(pcr == 0, "zero pcr");
    kani::cover!(pcr == PCR_MODULUS - 1, "max valid pcr");
    kani::cover!(pcr == u64::MAX, "u64 max pcr");
    kani::cover!(rem == 299 && pcr < PCR_MODULUS, "max extension remainder");
}

#[kani::proof]
fn unwrapper_new_clamps_modulus_and_max_step() {
    let raw_modulus: u64 = kani::any();
    let raw_max_step: u64 = kani::any();
    let unwrapper = Unwrapper::new(raw_modulus, raw_max_step);

    let expected_modulus = raw_modulus.clamp(2, 1u64 << 48);
    let expected_max_step = raw_max_step.min(expected_modulus / 2);

    assert!(unwrapper.modulus == expected_modulus);
    assert!(unwrapper.modulus >= 2 && unwrapper.modulus <= (1u64 << 48));
    assert!(unwrapper.max_step == expected_max_step);
    assert!(unwrapper.max_step <= unwrapper.modulus / 2);
    assert!(!unwrapper.primed);
    assert!(unwrapper.last().is_none());

    let default_ts = Unwrapper::for_timestamps();
    assert!(default_ts.modulus == TS_MODULUS);
    assert!(default_ts.max_step == DEFAULT_MAX_STEP);
    assert!(default_ts.last().is_none());

    kani::cover!(raw_modulus < 2, "modulus clamped up to 2");
    kani::cover!(raw_modulus > (1u64 << 48), "modulus clamped down to 2^48");
    kani::cover!(raw_modulus == TS_MODULUS, "exact ts modulus");
    kani::cover!(raw_max_step > expected_modulus / 2, "max_step clamped to half modulus");
    kani::cover!(raw_max_step == 0, "zero max_step preserved");
}

#[kani::proof]
fn unwrapper_ts_modulus_congruence_steps_and_prime_bounds() {
    let max_step: u64 = kani::any();
    let first_raw: u64 = kani::any();
    let mut unwrapper = Unwrapper::new(TS_MODULUS, max_step);

    let first = unwrapper.unwrap(first_raw);
    assert!(first.step == Step::First);
    assert!(first.ticks == (first_raw % TS_MODULUS) as i64);
    assert!(first.ticks.rem_euclid(TS_MODULUS as i64) as u64 == first_raw % TS_MODULUS);
    assert!(unwrapper.last() == Some(first.ticks));

    let primed_ticks: i64 = kani::any();
    let next_raw: u64 = kani::any();
    unwrapper.prime(primed_ticks);
    assert!(unwrapper.last() == Some(primed_ticks));

    let res = unwrapper.unwrap(next_raw);
    let wrapped_raw = next_raw % TS_MODULUS;
    assert!(res.ticks.rem_euclid(TS_MODULUS as i64) as u64 == wrapped_raw);
    assert!(unwrapper.last() == Some(res.ticks));
    assert!(res.step != Step::First);

    let phase = primed_ticks.rem_euclid(TS_MODULUS as i64) as u64;
    let ahead = (wrapped_raw + TS_MODULUS - phase) % TS_MODULUS;
    let (expected_delta, expected_step) = if ahead <= TS_MODULUS / 2 {
        let step = if ahead > unwrapper.max_step {
            Step::Discontinuity
        } else if phase + ahead >= TS_MODULUS {
            Step::Rollover
        } else {
            Step::Forward
        };
        (ahead as i64, step)
    } else {
        let behind = TS_MODULUS - ahead;
        let step = if behind > unwrapper.max_step { Step::Discontinuity } else { Step::Backward };
        (-(behind as i64), step)
    };

    match primed_ticks.checked_add(expected_delta) {
        Some(expected_ticks) => {
            assert!(res.ticks == expected_ticks);
            assert!(res.step == expected_step);
            match res.step {
                Step::Forward => {
                    assert!(res.ticks >= primed_ticks);
                    assert!((res.ticks - primed_ticks) as u64 <= unwrapper.max_step);
                }
                Step::Rollover => {
                    assert!(res.ticks > primed_ticks);
                    assert!((res.ticks - primed_ticks) as u64 <= unwrapper.max_step);
                    assert!(phase > wrapped_raw);
                }
                Step::Backward => {
                    assert!(res.ticks < primed_ticks);
                    assert!((primed_ticks - res.ticks) as u64 <= unwrapper.max_step);
                }
                Step::Discontinuity => {
                    assert!((res.ticks - primed_ticks).unsigned_abs() > unwrapper.max_step);
                }
                Step::First => unreachable!(),
            }
        }
        None => {
            assert!(res.ticks == wrapped_raw as i64);
            assert!(res.step == Step::Discontinuity);
        }
    }

    let after_reset_raw: u64 = kani::any();
    unwrapper.reset();
    assert!(unwrapper.last().is_none());
    let restarted = unwrapper.unwrap(after_reset_raw);
    assert!(restarted.step == Step::First);
    assert!(restarted.ticks == (after_reset_raw % TS_MODULUS) as i64);

    kani::cover!(res.step == Step::Forward && res.ticks == primed_ticks, "zero-delta forward");
    kani::cover!(res.step == Step::Forward && res.ticks > primed_ticks, "strictly forward");
    kani::cover!(res.step == Step::Rollover && primed_ticks >= 0, "positive rollover");
    kani::cover!(res.step == Step::Rollover && primed_ticks < 0, "negative-to-positive rollover");
    kani::cover!(res.step == Step::Backward && res.ticks >= 0, "positive backward");
    kani::cover!(res.step == Step::Backward && res.ticks < 0, "negative backward");
    kani::cover!(
        res.step == Step::Discontinuity && primed_ticks.checked_add(expected_delta).is_some(),
        "in-range discontinuity"
    );
    kani::cover!(
        primed_ticks > 0 && primed_ticks.checked_add(expected_delta).is_none(),
        "i64 max overflow resets to discontinuity"
    );
    kani::cover!(
        primed_ticks < 0 && primed_ticks.checked_add(expected_delta).is_none(),
        "i64 min underflow resets to discontinuity"
    );
}

#[kani::proof]
fn unwrapper_pcr_modulus_steps_and_congruence() {
    let max_step: u64 = kani::any();
    let epoch: i64 = kani::any();
    let phase: u64 = kani::any();
    let raw_pcr: u64 = kani::any();
    kani::assume(epoch >= -2 && epoch <= 2);
    kani::assume(phase < PCR_MODULUS);
    kani::assume(raw_pcr < PCR_MODULUS);

    let primed_ticks = epoch * (PCR_MODULUS as i64) + (phase as i64);
    let mut unwrapper = Unwrapper::new(PCR_MODULUS, max_step);
    unwrapper.prime(primed_ticks);

    let res = unwrapper.unwrap(raw_pcr);
    assert!(unwrapper.last() == Some(res.ticks));
    assert!(res.step != Step::First);

    let ahead = if raw_pcr >= phase { raw_pcr - phase } else { raw_pcr + PCR_MODULUS - phase };
    if ahead <= PCR_MODULUS / 2 {
        assert!(res.ticks == primed_ticks + (ahead as i64));
        if ahead > unwrapper.max_step {
            assert!(res.step == Step::Discontinuity);
        } else if phase + ahead >= PCR_MODULUS {
            assert!(res.step == Step::Rollover);
        } else {
            assert!(res.step == Step::Forward);
        }
    } else {
        let behind = PCR_MODULUS - ahead;
        assert!(res.ticks == primed_ticks - (behind as i64));
        if behind > unwrapper.max_step {
            assert!(res.step == Step::Discontinuity);
        } else {
            assert!(res.step == Step::Backward);
        }
    }

    let expected_epoch = if ahead <= PCR_MODULUS / 2 {
        if phase + ahead >= PCR_MODULUS { epoch + 1 } else { epoch }
    } else if raw_pcr > phase {
        epoch - 1
    } else {
        epoch
    };
    assert!(res.ticks == expected_epoch * (PCR_MODULUS as i64) + (raw_pcr as i64));

    kani::cover!(res.step == Step::Forward, "pcr forward");
    kani::cover!(res.step == Step::Rollover, "pcr rollover");
    kani::cover!(res.step == Step::Backward, "pcr backward");
    kani::cover!(res.step == Step::Discontinuity, "pcr discontinuity");
}

#[kani::proof]
fn unwrapper_extreme_and_odd_moduli_preserve_congruence() {
    let max_step: u64 = kani::any();
    let pick: u8 = kani::any();
    kani::assume(pick < 4);

    let (raw_modulus, step) = match pick {
        0 => {
            let primed_ticks: i64 = kani::any();
            let raw_value: u64 = kani::any();
            let mut unwrapper = Unwrapper::new(0, max_step);
            assert!(unwrapper.modulus == 2);
            unwrapper.prime(primed_ticks);
            let res = unwrapper.unwrap(raw_value);
            assert!(res.ticks.rem_euclid(2) as u64 == raw_value % 2);
            (0u64, res.step)
        }
        1 => {
            let primed_ticks: i64 = kani::any();
            let raw_value: u64 = kani::any();
            let mut unwrapper = Unwrapper::new(u64::MAX, max_step);
            assert!(unwrapper.modulus == (1u64 << 48));
            unwrapper.prime(primed_ticks);
            let res = unwrapper.unwrap(raw_value);
            assert!(res.ticks.rem_euclid(1i64 << 48) as u64 == raw_value % (1u64 << 48));
            (u64::MAX, res.step)
        }
        2 => {
            let primed_small: i16 = kani::any();
            let raw_small: u16 = kani::any();
            let primed_ticks = i64::from(primed_small);
            let raw_value = u64::from(raw_small);
            let mut unwrapper = Unwrapper::new(3, max_step);
            assert!(unwrapper.modulus == 3);
            unwrapper.prime(primed_ticks);
            let res = unwrapper.unwrap(raw_value);
            assert!(res.ticks.rem_euclid(3) as u64 == raw_value % 3);
            (3u64, res.step)
        }
        _ => {
            let primed_small: i16 = kani::any();
            let raw_small: u16 = kani::any();
            let primed_ticks = i64::from(primed_small);
            let raw_value = u64::from(raw_small);
            let mut unwrapper = Unwrapper::new(7, max_step);
            assert!(unwrapper.modulus == 7);
            unwrapper.prime(primed_ticks);
            let res = unwrapper.unwrap(raw_value);
            assert!(res.ticks.rem_euclid(7) as u64 == raw_value % 7);
            (7u64, res.step)
        }
    };

    kani::cover!(raw_modulus == 0 && step == Step::Rollover, "clamped min modulus rollover");
    kani::cover!(raw_modulus == u64::MAX && step == Step::Rollover, "clamped max modulus rollover");
    kani::cover!(raw_modulus == 3 && step == Step::Backward, "odd modulus 3 backward");
    kani::cover!(raw_modulus == 7 && step == Step::Discontinuity, "odd modulus 7 discontinuity");
}

#[kani::proof]
fn congruent_is_at_or_past_floor_and_preserves_residue() {
    let floor: i64 = kani::any();
    let raw: u64 = kani::any();
    let result = congruent(floor, raw);

    assert!(result >= floor);

    let modulus = TS_MODULUS as i64;
    let raw_residue = (raw % TS_MODULUS) as i64;
    let offset = (raw_residue - floor.rem_euclid(modulus)).rem_euclid(modulus);
    let exact = i128::from(floor) + i128::from(offset);

    if exact <= i128::from(i64::MAX) {
        assert!(i128::from(result) == exact);
        assert!(result.rem_euclid(modulus) == raw_residue);
        assert!(result - floor < modulus);
    } else {
        assert!(result == i64::MAX);
    }

    kani::cover!(floor == i64::MIN, "i64 min floor");
    kani::cover!(floor < 0 && result >= 0, "negative floor crosses zero");
    kani::cover!(result == floor, "already congruent at floor");
    kani::cover!(
        result > floor && exact <= i128::from(i64::MAX),
        "strictly advances without saturation"
    );
    kani::cover!(exact > i128::from(i64::MAX) && result == i64::MAX, "saturates at i64 max");
}

fn assert_spans_sorted(spans: &Spans) {
    let mut check = 1usize;
    while check < spans.spans.len() {
        assert!(spans.spans[check - 1].byte < spans.spans[check].byte);
        check += 1;
    }
}

#[kani::proof]
#[kani::unwind(8)]
fn spans_at_and_clear_match_specification() {
    let query_byte: u64 = kani::any();
    let empty_spans = Spans::default();
    assert!(empty_spans.is_empty());
    assert!(empty_spans.len() == 0);
    assert!(empty_spans.at(query_byte).is_none());

    let count: usize = kani::any();
    kani::assume(count <= 4);

    let mut entries = Vec::with_capacity(4);
    let mut prev_byte = 0u64;
    let mut idx = 0usize;
    while idx < count {
        let byte: u64 = kani::any();
        if idx > 0 {
            kani::assume(byte > prev_byte);
        }
        prev_byte = byte;
        entries.push(Span { byte, from: 0, ticks: idx as i64, shift_ns: (idx as i64) * 10 });
        idx += 1;
    }

    let mut spans = Spans { spans: entries };
    assert!(spans.len() == count);
    assert!(spans.is_empty() == (count == 0));

    let found = spans.at(query_byte);
    let mut expected: Option<Span> = None;
    let mut scan = 0usize;
    while scan < count {
        let candidate = spans.spans[scan];
        if candidate.byte <= query_byte {
            expected = Some(candidate);
        }
        scan += 1;
    }
    assert!(found == expected);

    kani::cover!(count == 0 && found.is_none(), "empty spans lookup");
    kani::cover!(count > 0 && found.is_none(), "query before first span");
    kani::cover!(matches!(found, Some(span) if span.byte == query_byte), "exact byte match");
    kani::cover!(matches!(found, Some(span) if span.byte < query_byte), "interior byte match");
    kani::cover!(count == 4 && query_byte == u64::MAX && found.is_some(), "u64 max lookup");

    spans.clear();
    assert!(spans.is_empty());
    assert!(spans.len() == 0);
    assert!(spans.at(query_byte).is_none());
}

#[kani::proof]
#[kani::unwind(6)]
fn spans_note_preserves_sorted_order_and_replaces() {
    let count: usize = kani::any();
    kani::assume(count <= 3);

    let mut initial = [Span { byte: 0, from: 0, ticks: 0, shift_ns: 0 }; 3];
    let mut entries = Vec::with_capacity(4);
    let mut idx = 0usize;
    while idx < count {
        let byte: u64 = kani::any();
        if idx > 0 {
            kani::assume(byte > initial[idx - 1].byte);
        }
        let span = Span { byte, from: 0, ticks: idx as i64, shift_ns: (idx as i64) * 10 };
        initial[idx] = span;
        entries.push(span);
        idx += 1;
    }

    let inserted = Span { byte: kani::any(), from: 0, ticks: 99, shift_ns: 990 };
    let mut existed = false;
    let mut check = 0usize;
    while check < count {
        if initial[check].byte == inserted.byte {
            existed = true;
        }
        check += 1;
    }

    let mut spans = Spans { spans: entries };
    spans.note(inserted);

    let expected_len = if existed { count } else { count + 1 };
    assert!(spans.len() == expected_len);
    assert!(!spans.is_empty());
    assert_spans_sorted(&spans);

    let mut found_inserted = false;
    let mut pos = 0usize;
    while pos < spans.spans.len() {
        if spans.spans[pos].byte == inserted.byte {
            assert!(spans.spans[pos] == inserted);
            found_inserted = true;
        }
        pos += 1;
    }
    assert!(found_inserted);

    let mut verify = 0usize;
    while verify < count {
        let prior = initial[verify];
        if prior.byte != inserted.byte {
            let mut present = false;
            let mut scan = 0usize;
            while scan < spans.spans.len() {
                if spans.spans[scan] == prior {
                    present = true;
                }
                scan += 1;
            }
            assert!(present);
        }
        verify += 1;
    }

    kani::cover!(count == 0, "insert into empty spans");
    kani::cover!(existed, "replace existing span at same byte");
    kani::cover!(
        !existed && count > 0 && inserted.byte < initial[0].byte,
        "insert before first span"
    );
    kani::cover!(
        !existed
            && count >= 2
            && inserted.byte > initial[0].byte
            && inserted.byte < initial[1].byte,
        "insert in middle of spans"
    );
    kani::cover!(
        !existed && count > 0 && inserted.byte > initial[count - 1].byte,
        "append after last span"
    );
}
