use super::*;

const POOL_SIZE: usize = 4;

/// Builds an arbitrary valid AV1 DPB slot state over `0..POOL_SIZE - 1` (reserving the last slot
/// as free for a newly decoded frame) and returns the matching live bitmap.
fn arbitrary_dpb_state() -> (Dpb, [bool; POOL_SIZE]) {
    let mut dpb = Dpb::new();
    dpb.awaiting_key = kani::any();
    dpb.stale = kani::any();
    let mut live = [false; POOL_SIZE];
    let mut idx = 0usize;
    while idx < NUM_SLOTS {
        if kani::any() {
            let slot_num: u16 = kani::any();
            kani::assume((slot_num as usize) < POOL_SIZE - 1);
            let showable: bool = kani::any();
            dpb.slots[idx] = Some(Ref { slot: Slot(slot_num), showable });
            live[slot_num as usize] = true;
        }
        idx += 1;
    }
    (dpb, live)
}

fn apply_events(live: &mut [bool; POOL_SIZE], events: &Events) {
    assert!(!events.overflowed());
    let slice = events.as_slice();
    let mut idx = 0usize;
    while idx < slice.len() {
        match slice[idx] {
            Event::Output(slot) => {
                let pos = slot.0 as usize;
                assert!(pos < POOL_SIZE);
                assert!(live[pos]);
            }
            Event::Release(slot) => {
                let pos = slot.0 as usize;
                assert!(pos < POOL_SIZE);
                assert!(live[pos]);
                live[pos] = false;
            }
        }
        idx += 1;
    }
}

fn check_dpb_matches_pool(dpb: &Dpb, live: &[bool; POOL_SIZE]) {
    let mut slot_idx = 0usize;
    while slot_idx < POOL_SIZE {
        assert!(dpb.holds(Slot(slot_idx as u16)) == live[slot_idx]);
        slot_idx += 1;
    }
}

fn symbolic_header() -> FrameHeader {
    let mut header = FrameHeader::EMPTY;
    let kind: u8 = kani::any();
    match kind % 5 {
        0 => {
            header.frame_type = FrameType::Key;
            header.refresh_frame_flags = kani::any();
        }
        1 => {
            header.frame_type = FrameType::IntraOnly;
            header.refresh_frame_flags = kani::any();
        }
        2 => {
            header.frame_type = FrameType::Inter;
            header.show_existing_frame = true;
            header.frame_to_show_map_idx = kani::any::<u8>() & 7;
        }
        3 => {
            header.frame_type = FrameType::Key;
            header.show_existing_frame = true;
            header.frame_to_show_map_idx = kani::any::<u8>() & 7;
            header.refresh_frame_flags = 0xFF;
        }
        _ => {
            header.frame_type = FrameType::Inter;
            header.ref_frame_idx = [
                kani::any::<u8>() & 7,
                kani::any::<u8>() & 7,
                kani::any::<u8>() & 7,
                kani::any::<u8>() & 7,
                kani::any::<u8>() & 7,
                kani::any::<u8>() & 7,
                kani::any::<u8>() & 7,
            ];
            header.refresh_frame_flags = kani::any();
        }
    }
    header.show_frame = kani::any();
    header.showable_frame = kani::any();
    header
}

#[kani::proof]
#[kani::unwind(10)]
fn av1_dpb_begin_end_preserves_slot_contract() {
    let (mut dpb, mut live) = arbitrary_dpb_state();
    let mut events = Events::new();
    let header = symbolic_header();

    match dpb.begin(&header, &mut events) {
        Ok(fate) => {
            apply_events(&mut live, &events);
            check_dpb_matches_pool(&dpb, &live);

            if header.show_existing_frame && header.frame_type == FrameType::Key {
                assert!(fate == Fate::Skip);
                assert!(!dpb.awaiting_key());
                let mut slot_idx = 0usize;
                while slot_idx < NUM_SLOTS {
                    if let Some(entry) = dpb.slots()[slot_idx] {
                        assert!(!entry.showable);
                    }
                    slot_idx += 1;
                }
                kani::cover!(true, "key show_existing_frame refreshed all slots");
            }

            if fate == Fate::Skip {
                dpb.end(&header, fate, Slot(0), &mut events);
                assert!(events.as_slice().is_empty());
            } else {
                let fresh = Slot((POOL_SIZE - 1) as u16);
                live[fresh.0 as usize] = true;
                dpb.end(&header, fate, fresh, &mut events);
                apply_events(&mut live, &events);
                kani::cover!(!live[fresh.0 as usize], "unrefreshed frame released immediately");
            }
            check_dpb_matches_pool(&dpb, &live);
        }
        Err(DpbError::MissingReference) => {
            apply_events(&mut live, &events);
            check_dpb_matches_pool(&dpb, &live);
            kani::cover!(true, "missing reference rejected");
        }
        Err(DpbError::NotShowable) => {
            apply_events(&mut live, &events);
            check_dpb_matches_pool(&dpb, &live);
            kani::cover!(true, "non-showable frame rejected");
        }
        Err(_) => {
            assert!(false);
        }
    }
}

#[kani::proof]
#[kani::unwind(10)]
fn av1_dpb_begin_abandon_preserves_slot_contract() {
    let (mut dpb, mut live) = arbitrary_dpb_state();
    let mut events = Events::new();
    let header = symbolic_header();

    if let Ok(fate) = dpb.begin(&header, &mut events) {
        apply_events(&mut live, &events);
        check_dpb_matches_pool(&dpb, &live);
        if fate != Fate::Skip {
            dpb.abandon(&header, &mut events);
            apply_events(&mut live, &events);
            check_dpb_matches_pool(&dpb, &live);
            kani::cover!(true, "abandoned frame emptied refreshed slots");
        }
    }
}

#[kani::proof]
#[kani::unwind(10)]
fn av1_dpb_discard_and_drop_frames_release_every_live_slot_once() {
    let (mut dpb, mut live) = arbitrary_dpb_state();
    let mut events = Events::new();
    let had_live = live[0] || live[1] || live[2];

    if kani::any() {
        dpb.discard(&mut events);
        assert!(dpb.awaiting_key());
        assert!(dpb.stale == 0);
    } else {
        dpb.drop_frames(&mut events);
    }
    apply_events(&mut live, &events);
    check_dpb_matches_pool(&dpb, &live);

    let mut slot_idx = 0usize;
    while slot_idx < POOL_SIZE {
        assert!(!live[slot_idx]);
        slot_idx += 1;
    }
    kani::cover!(had_live, "released at least one live slot");
}
