use std::alloc::Allocator;

use super::*;

/// Stands in for `Vec::push`, and proves the push fits the room `solver` made.
#[allow(unsafe_code)]
fn push_in_room<T, A: Allocator>(vec: &mut Vec<T, A>, value: T) {
    let len = vec.len();
    assert!(len < vec.capacity());
    // SAFETY: `len` is under the capacity, so the slot is allocated and past every element.
    unsafe {
        vec.as_mut_ptr().add(len).write(value);
        vec.set_len(len + 1);
    }
}

/// Stands in for `Vec::reserve`, and proves the room is there.
fn room_is_there<T, A: Allocator>(vec: &mut Vec<T, A>, additional: usize) {
    assert!(additional <= vec.capacity() - vec.len());
}

/// A table over an array of the proof, whose reads are cheaper to solve than those of bytes off the
/// heap. No proof grows or drops one.
#[allow(unsafe_code)]
fn table<T: Copy>(room: &mut [T]) -> Vec<T> {
    // SAFETY: `room` outlives the solver that holds the table, which is forgotten.
    unsafe { Vec::from_raw_parts(room.as_mut_ptr(), 0, room.len()) }
}

fn over_values(vals: &mut [Value]) -> Solver {
    Solver { vals: table(vals), ..Solver::default() }
}

fn over_offers(doms: &mut [Dom], alts: &mut [Alt]) -> Solver {
    Solver { doms: table(doms), alts: table(alts), ..Solver::default() }
}

const NO_VALUE: Value = Value::Int(0);
const NO_DOM: Dom = Dom { field: FieldId(0), c: DomC::Any, pref: NONE, from: NONE };
const NO_ALT: Alt = Alt { family: FAMILY, wild: false, at: 0, n: 0, pa: NONE, pb: NONE };

fn int() -> Value {
    Value::Int(i64::from(kani::any::<i8>()))
}

/// Any rank under any spelling, read by `ranked`.
fn rat() -> Value {
    Value::Rat(kani::any(), kani::any())
}

/// Stands in for the cross product, which orders fractions by value. A meet reads their order
/// alone, the numerator is the rank and the denominator a spelling, zero has no order.
fn ranked(left: (i32, i32), right: (i32, i32)) -> Option<core::cmp::Ordering> {
    (left.1 != 0 && right.1 != 0).then(|| left.0.cmp(&right.0))
}

/// Stands in for `lattice` where no two integer ranges meet, and proves none do.
fn no_two_int_ranges(_: (i128, i128, i128), _: (i128, i128, i128)) -> Lattice {
    unreachable!()
}

fn on(value: i64, (min, max, step): (i64, i64, i64)) -> bool {
    min <= value && value <= max && value.abs_diff(min) % step.unsigned_abs() == 0
}

/// A value is in the met lattice exactly when it is on both.
fn lattice_is_exact(left: (i64, i64, i64), right: (i64, i64, i64), value: i64) -> Lattice {
    let wide = |(min, max, step)| (i128::from(min), i128::from(max), i128::from(step));

    let met = lattice(wide(left), wide(right));

    let held = match met {
        Lattice::Empty => false,
        Lattice::One(only) => value == only,
        Lattice::Two(low, high) => {
            assert!(low < high);
            value == low || value == high
        }
        Lattice::Range(min, max, step) => {
            assert!(min < max && step > 0);
            on(value, (min, max, step))
        }
    };
    assert!(held == (on(value, left) && on(value, right)));
    kani::cover!(held, "a common value");
    met
}

#[kani::proof]
#[kani::unwind(3)]
fn unstepped_64_bit_ranges_meet_to_exactly_their_common_values() {
    let met =
        lattice_is_exact((kani::any(), kani::any(), 1), (kani::any(), kani::any(), 1), kani::any());
    kani::cover!(matches!(met, Lattice::Range(i64::MIN, i64::MAX, 1)), "the whole of i64");
    kani::cover!(matches!(met, Lattice::One(_)), "one value");
    kani::cover!(matches!(met, Lattice::Empty), "apart");
}

/// Alignments of 4 and 16, any 64 bit ends.
#[kani::proof]
#[kani::unwind(4)]
fn aligned_64_bit_ranges_meet_to_exactly_their_common_values() {
    let met = lattice_is_exact(
        (kani::any(), kani::any(), 4),
        (kani::any(), kani::any(), 16),
        kani::any(),
    );
    kani::cover!(matches!(met, Lattice::Range(_, _, 16)), "the coarser step");
}

/// Steps 4 and 6, which share a factor, over every pair of 8 bit ranges.
#[kani::proof]
#[kani::unwind(6)]
fn ranges_whose_steps_share_a_factor_meet_to_exactly_their_common_values() {
    let end = || i64::from(kani::any::<i8>());
    let met = lattice_is_exact((end(), end(), 4), (end(), end(), 6), end());
    kani::cover!(matches!(met, Lattice::Range(_, _, 12)), "the lcm");
    kani::cover!(matches!(met, Lattice::Empty), "never aligned or apart");
}

/// Ranges from the low end of i64 to its high end, up to 15 short of either. The lcm of the steps
/// is past i64, which leaves two common values at most.
#[kani::proof]
#[kani::unwind(6)]
fn ranges_whose_common_step_is_past_64_bits_meet_to_exactly_their_common_values() {
    let short = || i64::from(kani::any::<u8>() & 15);
    let ends = || (i64::MIN + short(), i64::MAX - short());
    let ((left_min, left_max), (right_min, right_max)) = (ends(), ends());
    let met =
        lattice_is_exact((left_min, left_max, 1 << 62), (right_min, right_max, 3), kani::any());
    kani::cover!(matches!(met, Lattice::Two(..)), "both ends");
}

/// `left` met with `right` accepts `value` exactly when both do, and a side said to be kept is the
/// whole result.
fn meet_is_exact(solver: &mut Solver, left: DomC, right: DomC, value: Value) -> (DomC, bool) {
    let (in_left, in_right) = (solver.accepts(left, value), solver.accepts(right, value));

    let (met, kept) = solver.meet_which(left, right);

    let held = solver.accepts(met, value);
    assert!(held == (in_left && in_right));
    assert!(kept & KEPT_A == 0 || (met == left && held == in_left));
    assert!(kept & KEPT_B == 0 || held == in_right);
    (met, held)
}

/// Three 8 bit integers and two, any order, repeats among them.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(std::vec::Vec::push, push_in_room)]
#[kani::stub(std::vec::Vec::reserve, room_is_there)]
#[kani::stub(lattice, no_two_int_ranges)]
fn two_sets_meet_to_exactly_the_values_in_both() {
    let mut vals = [NO_VALUE; 8];
    let mut solver = over_values(&mut vals);
    let before = [int(), int(), int(), int(), int()];
    solver.vals.extend_from_slice(&before);

    let (met, held) = meet_is_exact(&mut solver, DomC::Set(0, 3), DomC::Set(3, 2), int());

    let at: usize = kani::any();
    kani::assume(at < 5);
    assert!(solver.vals[at] == before[at], "both sets stay as they were");

    kani::cover!(matches!(met, DomC::Set(5, 2)) && held, "two of the three");
    kani::cover!(matches!(met, DomC::Set(0, 3)) && held, "all three");
    kani::cover!(matches!(met, DomC::Eq(_)) && held, "one");
    kani::cover!(matches!(met, DomC::Empty), "nothing in common");
    core::mem::forget(solver);
}

/// Any five fractions, zero denominators among them.
#[kani::proof]
#[kani::unwind(4)]
#[kani::stub(std::vec::Vec::push, push_in_room)]
#[kani::stub(std::vec::Vec::reserve, room_is_there)]
#[kani::stub(lattice, no_two_int_ranges)]
#[kani::stub(crate::format::rat_cmp, ranked)]
fn two_rational_ranges_meet_to_exactly_their_common_values() {
    let mut vals = [NO_VALUE; 9];
    let mut solver = over_values(&mut vals);
    let (step, value) = (Value::Int(1), rat());
    let (left, right) = ((rat(), rat()), (rat(), rat()));
    // Equal ranges are shared instead of met.
    kani::assume(left != right);
    solver.vals.extend_from_slice(&[left.0, left.1, step, right.0, right.1, step]);
    let inside = |(min, max): (Value, Value)| min <= value && value <= max;

    let met = solver.meet(DomC::Range(0), DomC::Range(3));

    let held = match met {
        DomC::Empty => false,
        DomC::Eq(only) => only == value,
        DomC::Range(at) => {
            assert!(at == 6);
            inside((solver.vals[6], solver.vals[7]))
        }
        _ => unreachable!(),
    };
    assert!(held == (inside(left) && inside(right)));
    kani::cover!(matches!(met, DomC::Range(_)) && held, "ranges overlap");
    kani::cover!(matches!(met, DomC::Eq(_)) && held, "ranges touch");
    kani::cover!(matches!(met, DomC::Empty), "nothing in common");
    core::mem::forget(solver);
}

/// Stands in for the cross product where every value is an integer, and proves none is a fraction.
fn no_fractions(_: (i32, i32), _: (i32, i32)) -> Option<core::cmp::Ordering> {
    unreachable!()
}

fn choice_is_in(solver: &Solver, domain: DomC) {
    let (liked, second, value) = (int(), int(), int());

    let choice = solver.choose(domain, Some(liked), Some(second));

    let Some((chosen, reason)) = choice else {
        unreachable!("only `Any` and `Empty` leave a field open");
    };
    if solver.accepts(domain, liked) {
        assert!((chosen, reason) == (liked, Reason::SrcPreferred));
    } else if solver.accepts(domain, second) {
        assert!((chosen, reason) == (second, Reason::SinkPreferred));
    }
    // A range upside down holds nothing, `choose` is not asked to notice.
    assert!(solver.accepts(domain, chosen) || !solver.accepts(domain, value));
    kani::cover!(reason == Reason::SinkPreferred, "the sink's preference");
    kani::cover!(!matches!(reason, Reason::SrcPreferred | Reason::SinkPreferred), "its own");
}

/// The chosen value is a preference the domain holds, the src's first, else one of its own.
#[kani::proof]
#[kani::unwind(4)]
#[kani::stub(std::vec::Vec::push, push_in_room)]
#[kani::stub(std::vec::Vec::reserve, room_is_there)]
#[kani::stub(crate::format::rat_cmp, no_fractions)]
fn a_choice_is_a_value_of_its_domain_unless_the_domain_holds_none() {
    let mut vals = [NO_VALUE; 6];
    let mut solver = over_values(&mut vals);
    solver.vals.extend_from_slice(&[int(), int(), int()]);
    solver.vals.extend_from_slice(&[int(), int(), Value::Int(3)]);
    match kani::any::<u8>() % 3 {
        0 => choice_is_in(&solver, DomC::Set(0, 3)),
        1 => choice_is_in(&solver, DomC::Range(3)),
        _ => choice_is_in(&solver, DomC::Eq(int())),
    }
    core::mem::forget(solver);
}

const FAMILY: FormatId = FormatId(1);
const FIELD: FieldId = FieldId(1);

fn dom(field: FieldId, c: DomC) -> Dom {
    Dom { field, c, pref: NONE, from: NONE }
}

fn alt(family: FormatId, wild: bool, at: u32, n: u32) -> Alt {
    Alt { family, wild, at, n, pa: NONE, pb: NONE }
}

fn covered_is_taken(solver: &mut Solver, taken: DomC, origin: DomC) {
    solver.doms.push(dom(FIELD, taken));
    solver.alts.push(alt(FAMILY, false, 0, 1));
    let value = int();
    kani::assume(solver.accepts(origin, value));

    let covered = solver.covers(List { at: 0, n: 1 }, FAMILY, FIELD, origin);

    assert!(!covered || solver.accepts(taken, value));
    kani::cover!(covered, "taken at every value");
    kani::cover!(!covered && solver.accepts(taken, value), "taken at some");
}

/// A field not marked unsettled is one the sink takes at every value its origin can announce.
#[kani::proof]
#[kani::unwind(4)]
#[kani::stub(std::vec::Vec::push, push_in_room)]
#[kani::stub(std::vec::Vec::reserve, room_is_there)]
#[kani::stub(crate::format::rat_cmp, no_fractions)]
fn a_covered_field_is_taken_at_every_value_its_origin_can_announce() {
    let (mut vals, mut doms, mut alts) = ([NO_VALUE; 8], [NO_DOM; 1], [NO_ALT; 1]);
    let mut solver = over_offers(&mut doms, &mut alts);
    solver.vals = table(&mut vals);
    solver.vals.extend_from_slice(&[int(), int(), Value::Int(4)]);
    solver.vals.extend_from_slice(&[int(), int(), Value::Int(8)]);
    solver.vals.extend_from_slice(&[int(), int()]);
    match kani::any::<u8>() % 3 {
        0 => covered_is_taken(&mut solver, DomC::Range(0), DomC::Range(3)),
        1 => covered_is_taken(&mut solver, DomC::Range(3), DomC::Range(0)),
        _ => covered_is_taken(&mut solver, DomC::Range(0), DomC::Set(6, 2)),
    }
    core::mem::forget(solver);
}
