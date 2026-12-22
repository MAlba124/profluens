use super::*;

#[kani::proof]
fn timestamp_sentinel_and_accessors_are_consistent() {
    let raw_nanos: u64 = kani::any();
    let stamp = Timestamp::from_nanos(raw_nanos);

    assert!(stamp.0 == raw_nanos);
    assert!(stamp.is_none() == (raw_nanos == u64::MAX));
    assert!(stamp.is_some() == !stamp.is_none());
    assert!(stamp.nanos() == if stamp.is_none() { None } else { Some(raw_nanos) });

    if stamp.is_some() {
        assert!(stamp <= Timestamp::MAX);
        assert!(stamp < Timestamp::NONE);
    } else {
        assert!(stamp == Timestamp::NONE);
    }

    kani::cover!(stamp == Timestamp::ZERO, "zero timestamp");
    kani::cover!(stamp == Timestamp::MAX, "max valid timestamp");
    kani::cover!(stamp == Timestamp::NONE, "none sentinel");
}

#[kani::proof]
fn timestamp_from_micros_saturates_below_none() {
    const MAX_MICROS: u64 = Timestamp::MAX.0 / 1_000;
    let micros: u64 = kani::any();
    let stamp = Timestamp::from_micros(micros);

    assert!(stamp.is_some());
    assert!(stamp <= Timestamp::MAX);
    if micros <= MAX_MICROS {
        assert!(stamp.0 == micros * 1_000);
    } else {
        assert!(stamp == Timestamp::MAX);
    }
    assert!(Timestamp::from_micros(MAX_MICROS) < Timestamp::from_micros(MAX_MICROS + 1));

    kani::cover!(micros > 0 && stamp < Timestamp::MAX, "micros exact");
    kani::cover!(micros == MAX_MICROS, "micros max exact boundary");
    kani::cover!(micros == MAX_MICROS + 1 && stamp == Timestamp::MAX, "micros saturates at max");
}

#[kani::proof]
fn timestamp_from_millis_saturates_below_none() {
    const MAX_MILLIS: u64 = Timestamp::MAX.0 / 1_000_000;
    let millis: u64 = kani::any();
    let stamp = Timestamp::from_millis(millis);

    assert!(stamp.is_some());
    assert!(stamp <= Timestamp::MAX);
    if millis <= MAX_MILLIS {
        assert!(stamp.0 == millis * 1_000_000);
    } else {
        assert!(stamp == Timestamp::MAX);
    }
    assert!(Timestamp::from_millis(MAX_MILLIS) < Timestamp::from_millis(MAX_MILLIS + 1));

    kani::cover!(millis > 0 && stamp < Timestamp::MAX, "millis exact");
    kani::cover!(millis == MAX_MILLIS, "millis max exact boundary");
    kani::cover!(millis == MAX_MILLIS + 1 && stamp == Timestamp::MAX, "millis saturates at max");
}

#[kani::proof]
fn timestamp_from_secs_saturates_below_none() {
    const MAX_SECS: u64 = Timestamp::MAX.0 / 1_000_000_000;
    let secs: u64 = kani::any();
    let stamp = Timestamp::from_secs(secs);

    assert!(stamp.is_some());
    assert!(stamp <= Timestamp::MAX);
    if secs <= MAX_SECS {
        assert!(stamp.0 == secs * 1_000_000_000);
    } else {
        assert!(stamp == Timestamp::MAX);
    }
    assert!(Timestamp::from_secs(MAX_SECS) < Timestamp::from_secs(MAX_SECS + 1));

    kani::cover!(secs > 0 && stamp < Timestamp::MAX, "secs exact");
    kani::cover!(secs == MAX_SECS, "secs max exact boundary");
    kani::cover!(secs == MAX_SECS + 1 && stamp == Timestamp::MAX, "secs saturates at max");
}

#[kani::proof]
fn timestamp_saturating_add_propagates_none_and_is_monotonic() {
    let lhs = Timestamp(kani::any());
    let rhs = Timestamp(kani::any());
    let third = Timestamp(kani::any());
    let sum = lhs.saturating_add(rhs);

    assert!(sum == rhs.saturating_add(lhs));
    assert!(lhs.saturating_add(Timestamp::ZERO) == lhs);
    assert!(
        lhs.saturating_add(rhs).saturating_add(third)
            == lhs.saturating_add(rhs.saturating_add(third))
    );

    if lhs.is_none() || rhs.is_none() {
        assert!(sum == Timestamp::NONE);
    } else {
        assert!(sum.is_some());
        assert!(sum <= Timestamp::MAX);
        let exact =
            (u128::from(lhs.0) + u128::from(rhs.0)).min(u128::from(Timestamp::MAX.0)) as u64;
        assert!(sum.0 == exact);
        assert!(sum >= lhs && sum >= rhs);
    }

    let lhs_hi = Timestamp(kani::any());
    let rhs_hi = Timestamp(kani::any());
    if lhs.is_some()
        && rhs.is_some()
        && lhs_hi.is_some()
        && rhs_hi.is_some()
        && lhs <= lhs_hi
        && rhs <= rhs_hi
    {
        assert!(sum <= lhs_hi.saturating_add(rhs_hi));
    }

    kani::cover!(lhs.is_none() && rhs.is_some(), "lhs none propagates");
    kani::cover!(lhs.is_some() && rhs.is_none(), "rhs none propagates");
    kani::cover!(
        lhs.is_some()
            && rhs.is_some()
            && u128::from(lhs.0) + u128::from(rhs.0) == u128::from(u64::MAX),
        "sum at u64 max clamps to MAX"
    );
    kani::cover!(
        lhs.is_some()
            && rhs.is_some()
            && u128::from(lhs.0) + u128::from(rhs.0) > u128::from(u64::MAX),
        "sum past u64 max clamps to MAX"
    );
    kani::cover!(
        lhs.is_some() && rhs.is_some() && lhs.0 > 0 && rhs.0 > 0 && sum < Timestamp::MAX,
        "exact non-zero sum"
    );
}

#[kani::proof]
fn timestamp_saturating_sub_propagates_none_and_is_monotonic() {
    let lhs = Timestamp(kani::any());
    let rhs = Timestamp(kani::any());
    let other = Timestamp(kani::any());
    let diff = lhs.saturating_sub(rhs);

    assert!(lhs.saturating_sub(Timestamp::ZERO) == lhs);

    if lhs.is_none() || rhs.is_none() {
        assert!(diff == Timestamp::NONE);
    } else {
        assert!(diff.is_some());
        assert!(diff <= lhs);
        assert!(lhs.saturating_sub(lhs) == Timestamp::ZERO);
        if lhs <= rhs {
            assert!(diff == Timestamp::ZERO);
        } else {
            assert!(diff.0 == lhs.0 - rhs.0);
            assert!(diff.saturating_add(rhs) == lhs);
        }
        if other.is_some() {
            if lhs <= other {
                assert!(diff <= other.saturating_sub(rhs));
            }
            if rhs <= other {
                assert!(diff >= lhs.saturating_sub(other));
            }
        }
    }

    kani::cover!(lhs.is_none() && rhs.is_some(), "lhs none propagates");
    kani::cover!(lhs.is_some() && rhs.is_none(), "rhs none propagates");
    kani::cover!(lhs.is_some() && rhs.is_some() && lhs < rhs, "underflow clamps to zero");
    kani::cover!(lhs.is_some() && rhs.is_some() && lhs > rhs, "positive difference");
}

#[kani::proof]
fn base_from_clock_clamps_to_non_negative_i64() {
    let clock = Timestamp(kani::any());
    let other = Timestamp(kani::any());
    let base = base_from_clock(clock);

    assert!(base >= 0);
    assert!(base != BASE_UNSET);
    if clock.0 <= i64::MAX as u64 {
        assert!(base as u64 == clock.0);
    } else {
        assert!(base == i64::MAX);
    }
    if clock <= other {
        assert!(base <= base_from_clock(other));
    }

    kani::cover!(clock == Timestamp::ZERO, "zero clock");
    kani::cover!(clock.0 > 0 && clock.0 < i64::MAX as u64, "interior clock");
    kani::cover!(clock.0 > i64::MAX as u64 && clock.is_some(), "valid clock clamped to i64 max");
    kani::cover!(clock == Timestamp::NONE, "none clock clamped to i64 max");
}

#[kani::proof]
fn running_time_is_bounded_and_monotonic() {
    let clock_ns: u64 = kani::any();
    let base: i64 = kani::any();
    let run = running_time(clock_ns, base);

    assert!(run.is_some());
    assert!(run <= Timestamp::MAX);

    let diff = i128::from(clock_ns) - i128::from(base);
    if diff <= 0 {
        assert!(run == Timestamp::ZERO);
    } else if diff >= i128::from(Timestamp::MAX.0) {
        assert!(run == Timestamp::MAX);
    } else {
        assert!(i128::from(run.0) == diff);
    }

    let clock_hi: u64 = kani::any();
    if clock_ns <= clock_hi {
        assert!(run <= running_time(clock_hi, base));
    }
    let base_hi: i64 = kani::any();
    if base <= base_hi {
        assert!(run >= running_time(clock_ns, base_hi));
    }

    kani::cover!(diff < 0, "clock behind base clamps to zero");
    kani::cover!(diff > 0 && diff < i128::from(Timestamp::MAX.0), "interior running time");
    kani::cover!(diff > i128::from(Timestamp::MAX.0), "overflow clamps to MAX");
    kani::cover!(base == i64::MIN && clock_ns == u64::MAX, "extreme negative base and max clock");
}

#[kani::proof]
fn deadline_propagates_none_is_bounded_and_inverts_running_time() {
    let base: i64 = kani::any();
    let running = Timestamp(kani::any());
    let latency = Timestamp(kani::any());
    let due = deadline(base, running, latency);

    assert!(due == deadline(base, latency, running));

    if running.is_none() || latency.is_none() {
        assert!(due == Timestamp::NONE);
    } else {
        assert!(due.is_some());
        assert!(due <= Timestamp::MAX);
        let total = i128::from(base) + i128::from(running.0) + i128::from(latency.0);
        if total <= 0 {
            assert!(due == Timestamp::ZERO);
        } else if total >= i128::from(Timestamp::MAX.0) {
            assert!(due == Timestamp::MAX);
        } else {
            assert!(i128::from(due.0) == total);
        }
    }

    let base_hi: i64 = kani::any();
    let running_hi = Timestamp(kani::any());
    let latency_hi = Timestamp(kani::any());
    if base <= base_hi
        && running.is_some()
        && running_hi.is_some()
        && running <= running_hi
        && latency.is_some()
        && latency_hi.is_some()
        && latency <= latency_hi
    {
        assert!(due <= deadline(base_hi, running_hi, latency_hi));
    }

    let clock_ns: u64 = kani::any();
    let raw_diff = i128::from(clock_ns) - i128::from(base);
    if raw_diff >= 0 && raw_diff <= i128::from(Timestamp::MAX.0) && clock_ns <= Timestamp::MAX.0 {
        assert!(
            deadline(base, running_time(clock_ns, base), Timestamp::ZERO) == Timestamp(clock_ns)
        );
    }

    kani::cover!(running.is_none() && latency.is_some(), "running none propagates");
    kani::cover!(running.is_some() && latency.is_none(), "latency none propagates");
    kani::cover!(
        running.is_some() && latency.is_some() && base < 0 && due == Timestamp::ZERO,
        "negative sum clamps to zero"
    );
    kani::cover!(
        running.is_some() && latency.is_some() && base > 0 && due == Timestamp::MAX,
        "large sum clamps to MAX"
    );
    kani::cover!(
        running.is_some() && latency.is_some() && due > Timestamp::ZERO && due < Timestamp::MAX,
        "interior deadline"
    );
    kani::cover!(
        raw_diff >= 0
            && raw_diff <= i128::from(Timestamp::MAX.0)
            && clock_ns <= Timestamp::MAX.0
            && clock_ns > 0
            && base < 0,
        "round trip with negative base"
    );
}

#[kani::proof]
fn rational_preserves_terms_and_validates_denominator() {
    let num: i32 = kani::any();
    let den: i32 = kani::any();
    let ratio = Rational::new(num, den);

    assert!(ratio.num == num);
    assert!(ratio.den == den);
    assert!(ratio.is_valid() == (den != 0));

    kani::cover!(num == i32::MIN && den == i32::MIN, "i32 min terms");
    kani::cover!(den == 0, "zero denominator invalid");
    kani::cover!(den < 0 && num > 0, "negative denominator valid");
    kani::cover!(num == 0 && den > 0, "zero numerator valid");
}

#[kani::proof]
fn rate_pack_and_unpack_round_trip_and_never_zero() {
    let word: u64 = kani::any();
    let unpacked = Rate::unpack(word);

    assert!(unpacked.num() >= 1);
    assert!(unpacked.den() >= 1);
    let raw_num = word as u16;
    let raw_den = (word >> 16) as u16;
    assert!(unpacked.num() == if raw_num == 0 { 1 } else { raw_num });
    assert!(unpacked.den() == if raw_den == 0 { 1 } else { raw_den });

    let num: u16 = kani::any();
    let den: u16 = kani::any();
    kani::assume(num > 0 && den > 0);
    let rate = Rate { num, den };
    let packed = rate.pack();
    assert!(packed >> 32 == 0);
    assert!(Rate::unpack(packed) == rate);

    kani::cover!(word == 0, "zero word unpacks to ONE");
    kani::cover!(raw_num == 0 && raw_den != 0, "zero num falls back to one");
    kani::cover!(raw_num != 0 && raw_den == 0, "zero den falls back to one");
    kani::cover!(num == u16::MAX && den == u16::MAX, "max u16 terms round trip");
}

#[kani::proof]
#[kani::unwind(12)]
fn rate_new_validates_reduces_and_bounds() {
    let num: i64 = kani::any();
    let den: i64 = kani::any();
    // Inputs bounded below F_12 = 144 finish Euclidean GCD in at most 10 iterations.
    kani::assume(num >= -128 && num <= 128);
    kani::assume(den >= -128 && den <= 128);

    let result = Rate::new(num, den);
    let abs_num = num.unsigned_abs();
    let abs_den = den.unsigned_abs();

    if num == 0 || den == 0 {
        assert!(result == Err(RateError::Zero));
    } else if (num < 0) != (den < 0) {
        assert!(result == Err(RateError::Negative));
    } else if abs_num > abs_den * Rate::LIMIT || abs_den > abs_num * Rate::LIMIT {
        assert!(result == Err(RateError::OutOfRange));
    } else {
        let rate = result.expect("in-range bounded terms fit in u16");
        assert!(rate.num() >= 1);
        assert!(rate.den() >= 1);
        assert!(abs_num * u64::from(rate.den()) == abs_den * u64::from(rate.num()));
        assert!(u64::from(rate.num()) <= u64::from(rate.den()) * Rate::LIMIT);
        assert!(u64::from(rate.den()) <= u64::from(rate.num()) * Rate::LIMIT);
        assert!(Rate::unpack(rate.pack()) == rate);

        let divisor: u16 = kani::any();
        kani::assume(divisor >= 2 && divisor <= 128);
        assert!(!(rate.num().is_multiple_of(divisor) && rate.den().is_multiple_of(divisor)));
    }

    kani::cover!(result == Err(RateError::Zero), "zero error");
    kani::cover!(result == Err(RateError::Negative), "negative error");
    kani::cover!(result == Err(RateError::OutOfRange), "out of range error");
    kani::cover!(
        matches!(result, Ok(rate) if rate.num() == 64 && rate.den() == 1),
        "max rate 64/1"
    );
    kani::cover!(
        matches!(result, Ok(rate) if rate.num() == 1 && rate.den() == 64),
        "min rate 1/64"
    );
    kani::cover!(num < 0 && den < 0 && result.is_ok(), "double negative accepted");
    kani::cover!(
        matches!(result, Ok(rate) if u64::from(rate.num()) < abs_num),
        "non-trivial reduction"
    );
}

#[kani::proof]
#[kani::unwind(8)]
fn rate_new_too_fine_boundary_around_u16_max() {
    let base: i64 = kani::any();
    let offset: i64 = kani::any();
    kani::assume(base >= 65_530 && base <= 65_540);
    kani::assume(offset >= -3 && offset <= 3);
    let num = base;
    let den = base + offset;

    let result = Rate::new(num, den);
    let abs_num = num.unsigned_abs();
    let abs_den = den.unsigned_abs();

    match result {
        Ok(rate) => {
            assert!(rate.num() >= 1 && rate.den() >= 1);
            assert!(abs_num * u64::from(rate.den()) == abs_den * u64::from(rate.num()));
            let divisor: u16 = kani::any();
            kani::assume(divisor >= 2 && divisor <= 3);
            assert!(!(rate.num().is_multiple_of(divisor) && rate.den().is_multiple_of(divisor)));
        }
        Err(RateError::TooFine) => {
            // Since |num - den| <= 3, gcd(num, den) divides |offset| <= 3.
            let common = if offset == 0 {
                abs_num
            } else {
                let gap = offset.unsigned_abs();
                if abs_num.is_multiple_of(gap) { gap } else { 1 }
            };
            assert!(
                abs_num / common > u64::from(u16::MAX) || abs_den / common > u64::from(u16::MAX)
            );
        }
        Err(_) => unreachable!(),
    }

    kani::cover!(
        matches!(result, Ok(rate) if rate.num() == u16::MAX && rate.den() == u16::MAX - 1),
        "max valid u16 rate"
    );
    kani::cover!(
        num > i64::from(u16::MAX) && result.is_ok(),
        "terms above u16 max reduce into range"
    );
    kani::cover!(result == Err(RateError::TooFine), "coprime terms above u16 max are too fine");
}

#[kani::proof]
#[kani::unwind(8)]
fn rate_new_handles_i64_extremes() {
    let pick_num: u8 = kani::any();
    let pick_den: u8 = kani::any();
    kani::assume(pick_num < 6 && pick_den < 6);

    let extremes = [i64::MIN, i64::MIN + 1, -1, 0, 1, i64::MAX];
    let num = extremes[usize::from(pick_num)];
    let den = extremes[usize::from(pick_den)];

    let result = Rate::new(num, den);
    if num == 0 || den == 0 {
        assert!(result == Err(RateError::Zero));
    } else if (num < 0) != (den < 0) {
        assert!(result == Err(RateError::Negative));
    } else if num == den {
        assert!(result == Ok(Rate::ONE));
    } else {
        assert!(matches!(result, Err(RateError::OutOfRange | RateError::TooFine)));
    }

    kani::cover!(num == i64::MIN && den == i64::MIN && result == Ok(Rate::ONE), "i64 min over min");
    kani::cover!(
        num == i64::MIN && den == 1 && result == Err(RateError::Negative),
        "i64 min over one"
    );
    kani::cover!(
        num == i64::MAX && den == 1 && result == Err(RateError::OutOfRange),
        "i64 max over one"
    );
    kani::cover!(
        num == i64::MIN && den == i64::MIN + 1 && result == Err(RateError::TooFine),
        "i64 min over min plus one"
    );
}

#[kani::proof]
#[kani::unwind(97)]
fn rate_new_worst_case_fibonacci_converges_within_bound() {
    const FIB_91: i64 = 4_660_046_610_375_530_309;
    const FIB_92: i64 = 7_540_113_804_746_346_429;

    let swap: bool = kani::any();
    let negate: bool = kani::any();
    let (base_num, base_den) = if swap { (FIB_91, FIB_92) } else { (FIB_92, FIB_91) };
    let (num, den) = if negate { (-base_num, -base_den) } else { (base_num, base_den) };

    let result = Rate::new(num, den);
    assert!(result == Err(RateError::TooFine));

    kani::cover!(swap && !negate, "fib91 over fib92");
    kani::cover!(!swap && negate, "negative fib92 over fib91");
}
