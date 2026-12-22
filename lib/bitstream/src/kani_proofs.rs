use super::*;

#[kani::proof]
#[kani::unwind(72)]
fn events_push_clamps_at_capacity_and_tracks_overflow() {
    let mut events = Events::new();
    let total: usize = kani::any();
    kani::assume(total <= MAX_EVENTS + 3);

    let mut count = 0usize;
    while count < total {
        let ev = if count & 1 == 0 {
            Event::Output(Slot(count as u16))
        } else {
            Event::Release(Slot(count as u16))
        };
        events.push(ev);
        count += 1;
    }

    let expected_len = total.min(MAX_EVENTS);
    assert!(events.as_slice().len() == expected_len);
    assert!(events.overflowed() == (total > MAX_EVENTS));

    if expected_len > 0 {
        let probe: usize = kani::any();
        kani::assume(probe < expected_len);
        let expected_ev = if probe & 1 == 0 {
            Event::Output(Slot(probe as u16))
        } else {
            Event::Release(Slot(probe as u16))
        };
        assert!(events.as_slice()[probe] == expected_ev);
    }

    kani::cover!(total == MAX_EVENTS, "exact capacity without overflow");
    kani::cover!(total > MAX_EVENTS, "overflow flagged past MAX_EVENTS");

    events.clear();
    assert!(events.as_slice().is_empty());
    assert!(!events.overflowed());
}
