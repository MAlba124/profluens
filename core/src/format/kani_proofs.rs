use core::cmp::Ordering;

use super::*;

fn any_value() -> Value {
    match kani::any::<u8>() % 3 {
        0 => Value::Int(kani::any()),
        1 => Value::Rat(kani::any(), kani::any()),
        _ => Value::Id(ValueId(kani::any())),
    }
}

/// Kani's overflow checks are the claim, over every numerator and denominator.
#[kani::proof]
fn two_rationals_of_any_parts_compare_without_overflow() {
    let (left, right) = ((kani::any(), kani::any()), (kani::any(), kani::any()));
    let order = rat_cmp(left, right);
    assert!(order.is_none() == (left.1 == 0 || right.1 == 0));
    kani::cover!(left == (i32::MIN, i32::MIN) && order.is_some(), "the lowest parts");
}

/// Every 32 bit numerator and denominator but zero.
#[kani::proof]
fn equal_rationals_are_the_ones_ordered_equal_at_full_width() {
    let parts: [i32; 4] = kani::any();
    kani::assume(parts[1] != 0 && parts[3] != 0);
    let (left, right) = (Value::Rat(parts[0], parts[1]), Value::Rat(parts[2], parts[3]));

    let order = left.partial_cmp(&right);

    assert!(order.is_some_and(|order| (left == right) == order.is_eq()));
    kani::cover!(
        left == right && parts == [i32::MIN, i32::MIN, 1, 1],
        "the widest rational is one"
    );
    kani::cover!(order == Some(Ordering::Less), "less");
}

/// Every pair but two fractions with an order, which the proof above has. Ids have no order, nor
/// has a zero denominator, both are equal by field.
#[kani::proof]
fn values_without_an_order_are_equal_by_field() {
    let (left, right) = (any_value(), any_value());
    let whole = |value| !matches!(value, Value::Rat(_, den) if den != 0);
    kani::assume(whole(left) || whole(right));

    let order = left.partial_cmp(&right);

    let same = match (left, right) {
        (Value::Int(left), Value::Int(right)) => {
            assert!(order == Some(left.cmp(&right)));
            left == right
        }
        (Value::Rat(left_num, left_den), Value::Rat(right_num, right_den)) => {
            assert!(order.is_none());
            (left_num, left_den) == (right_num, right_den)
        }
        (Value::Id(left), Value::Id(right)) => {
            assert!(order.is_none());
            left == right
        }
        _ => {
            assert!(order.is_none());
            false
        }
    };
    assert!((left == right) == same);
    kani::cover!(same && matches!(left, Value::Rat(5, 0)), "equal without an order");
    kani::cover!(
        !same && matches!((left, right), (Value::Rat(5, 0), Value::Rat(5, 1))),
        "one zero"
    );
    kani::cover!(same && matches!(left, Value::Id(_)), "one id");
}

/// Parts from -8 to 7, zero among them.
fn small_rat() -> Value {
    let part = || i32::from(kani::any::<i8>() >> 4);
    Value::Rat(part(), part())
}

#[kani::proof]
fn two_rationals_compare_alike_from_either_side() {
    let (left, right) = (small_rat(), small_rat());
    assert!((left == right) == (right == left));
    assert!(left.partial_cmp(&right) == right.partial_cmp(&left).map(Ordering::reverse));
    kani::cover!(left < right, "ordered");
}

/// `==` is transitive, so a set or a range that takes a value takes every spelling of it.
#[kani::proof]
fn two_spellings_of_a_rational_compare_alike_with_any_third() {
    let (first, second, third) = (small_rat(), small_rat(), small_rat());
    kani::assume(first == second);

    assert!((first == third) == (second == third));
    assert!(first.partial_cmp(&third) == second.partial_cmp(&third));

    kani::cover!(
        matches!((first, second), (Value::Rat(1, 2), Value::Rat(-2, -4))),
        "a sign and a factor apart"
    );
    kani::cover!(first.partial_cmp(&third) == Some(Ordering::Greater), "ordered");
    kani::cover!(matches!(first, Value::Rat(0, _)) && third == first, "zero");
}

/// The order is that of the numbers. One denominator orders by numerator, and a fraction equals its
/// multiples. Numerators and denominators of 8 bits.
#[kani::proof]
fn rationals_over_one_denominator_are_ordered_by_numerator() {
    let part = || i32::from(kani::any::<i8>());
    let (left, right, den) = (part(), part(), part());
    kani::assume(den != 0);
    let by_value = if den > 0 { left.cmp(&right) } else { right.cmp(&left) };
    assert!(Value::Rat(left, den).partial_cmp(&Value::Rat(right, den)) == Some(by_value));
    kani::cover!(den == -128 && by_value.is_lt(), "the widest denominator");
}

/// Parts from -8 to 7, multiplied by up to 8 either way.
#[kani::proof]
fn a_rational_equals_its_multiples() {
    let part = || i32::from(kani::any::<i8>() >> 4);
    let (num, den, factor) = (part(), part(), part());
    kani::assume(den != 0 && factor != 0);
    assert!(Value::Rat(num, den) == Value::Rat(num * factor, den * factor));
    kani::cover!(factor < 0 && den > 0 && num > 0, "a negative multiple");
}

/// `set` and `get` as a map, the reader of a format sees the last value written of each field.
#[kani::proof]
#[kani::unwind(18)]
fn a_format_holds_the_last_value_of_each_field_and_refuses_only_a_seventeenth() {
    let len: u8 = kani::any();
    kani::assume(len <= 16);
    let before: [u8; 16] = kani::any();
    let mut format = FixedFormat::new(FormatId(1));
    // Ids 0 to 15 in order, `set` keeps ids unique and which they are does not matter.
    for (at, field) in format.fields.iter_mut().enumerate() {
        *field = (FieldId(at as u32), Value::Int(i64::from(before[at])));
    }
    format.len = len;
    let (written, asked, value): (u8, u8, i64) = (kani::any(), kani::any(), kani::any());
    let known = written < len;

    let took = format.set(FieldId(u32::from(written)), Value::Int(value));

    assert!(took == (known || len < 16));
    assert!(format.len() == usize::from(len) + usize::from(took && !known));
    let held = match format.get(FieldId(u32::from(asked))) {
        Some(Value::Int(held)) => Some(held),
        None => None,
        _ => unreachable!(),
    };
    let wanted = match asked {
        _ if asked == written && took => Some(value),
        _ if asked < len => Some(i64::from(before[usize::from(asked)])),
        _ => None,
    };
    assert!(held == wanted);
    kani::cover!(!took, "a seventeenth field is refused");
    kani::cover!(took && known && len == 16, "a full format still takes a new value");
    kani::cover!(took && !known && len == 15, "the last free slot");
    kani::cover!(took && !known && len == 0, "the first field");
}
