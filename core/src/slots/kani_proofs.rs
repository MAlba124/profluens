use super::*;

const TABLES: usize = 3;

/// Slots as any adds and frees leave them, `live` of the tables held by any ids given so far, in
/// any order, the rest free in any order.
fn any_slots(live: usize) -> Slots {
    let ids: [u32; TABLES] = kani::any();
    let slots: [u32; TABLES] = kani::any();
    let next: u32 = kani::any();
    kani::assume(ids[0] < ids[1] && ids[1] < ids[2] && ids[2] < next);
    // Four billion elements are never added to one pipeline.
    kani::assume(next < FREE);
    kani::assume(slots.iter().all(|slot| (*slot as usize) < TABLES));
    kani::assume(slots[0] != slots[1] && slots[0] != slots[2] && slots[1] != slots[2]);
    let mut made = Slots {
        map: Vec::with_capacity(TABLES + 1),
        ids: Vec::with_capacity(TABLES + 1),
        free: Vec::with_capacity(TABLES + 1),
        next,
    };
    made.ids.extend([FREE; TABLES]);
    for at in 0..TABLES {
        if at < live {
            made.map.push((ids[at], slots[at]));
            made.ids[slots[at] as usize] = ids[at];
        } else {
            made.free.push(slots[at]);
        }
    }
    made
}

/// Every table is held by the one element that finds it or is free once.
fn assert_books(slots: &Slots) {
    let tables = slots.len();
    assert!(slots.map.len() + slots.free.len() == tables);
    let table: usize = kani::any();
    kani::assume(table < tables);
    let is_free = slots.free.iter().filter(|slot| **slot as usize == table).count();
    let holders = slots.map.iter().filter(|(_, slot)| *slot as usize == table).count();
    assert!(is_free + holders == 1, "a table held twice or lost");
    let id = slots.id(table);
    assert!((id == FREE) == (is_free == 1));
    assert!(id == FREE || (id < slots.next && slots.get(id) == Some(table)));
    assert!(slots.map.windows(2).all(|pair| pair[0].0 < pair[1].0));
}

/// What holds after one add or free is what was assumed before it, so it holds for any number.
#[kani::proof]
#[kani::unwind(6)]
fn live_elements_never_share_a_table_and_an_id_is_never_given_twice() {
    for live in 0..=TABLES {
        let mut slots = any_slots(live);
        let (next, other) = (slots.next(), kani::any::<u32>());
        let kept = slots.get(other);
        let (id, adds) = (kani::any::<u32>(), kani::any());
        if adds {
            let (id, slot, new) = slots.add();
            assert!(id == next && slots.next() == next + 1);
            assert!(new == (live == TABLES), "the tables grew with one free");
            assert!(slots.get(id) == Some(slot) && (other == id || slots.get(other) == kept));
        } else {
            let held = slots.get(id);
            assert!(slots.free(id) == held && slots.get(id).is_none());
            assert!(other == id || slots.get(other) == kept);
            kani::cover!(held == Some(1) && live == TABLES, "a full table freed");
            kani::cover!(held.is_none() && live == 2, "an id that is gone");
        }
        assert_books(&slots);
        kani::cover!(adds && live == TABLES, "a new table");
        kani::cover!(adds && live == 1, "a free table used again");
    }
}
