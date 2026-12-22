use super::*;
use crate::vp9::parse::{LoopFilterParams, QuantizationParams, SegmentationParams, TileInfo};

const POOL_SIZE: usize = 4;

fn blank_header() -> Vp9FrameHeader {
    Vp9FrameHeader {
        profile: 0,
        show_existing_frame: false,
        frame_to_show_map_idx: None,
        frame_type: FrameType::KeyFrame,
        show_frame: true,
        error_resilient_mode: false,
        intra_only: false,
        color_config: ColorConfig {
            bit_depth: 8,
            color_space: ColorSpace::Bt709,
            color_range_full: false,
            subsampling_x: true,
            subsampling_y: true,
        },
        frame_width: 64,
        frame_height: 64,
        render_width: 64,
        render_height: 64,
        reset_frame_context: 0,
        refresh_frame_flags: 0,
        refresh_frame_context: false,
        frame_parallel_decoding_mode: false,
        frame_context_idx: 0,
        loop_filter: LoopFilterParams {
            level: 0,
            sharpness: 0,
            delta_enabled: false,
            delta_update: false,
            ref_deltas: [None; 4],
            mode_deltas: [None; 2],
        },
        quantization: QuantizationParams {
            base_q_idx: 0,
            delta_q_y_dc: 0,
            delta_q_uv_dc: 0,
            delta_q_uv_ac: 0,
            lossless: true,
        },
        segmentation: SegmentationParams::default_disabled(),
        tile_info: TileInfo { tile_cols_log2: 0, tile_rows_log2: 0 },
        header_size_in_bytes: 0,
        uncompressed_header_size_bytes: 0,
        ref_frame_idx: None,
        ref_frame_sign_bias: [false; 3],
        allow_high_precision_mv: false,
        interpolation_filter: 0,
    }
}

/// Builds an arbitrary valid DPB state over slots `0..POOL_SIZE` (leaving at least one free slot
/// for a new decoded frame) and returns the matching live bitmap.
fn arbitrary_dpb_state() -> (Dpb, [bool; POOL_SIZE]) {
    let mut dpb = Dpb::new();
    dpb.awaiting_key = kani::any();
    let mut live = [false; POOL_SIZE];
    // Reserve slot `POOL_SIZE - 1` as free so a decoded frame always has a fresh slot available.
    let mut idx = 0usize;
    while idx < NUM_SLOTS {
        if kani::any() {
            let slot_num: u16 = kani::any();
            kani::assume((slot_num as usize) < POOL_SIZE - 1);
            dpb.slots[idx] = Some(Ref { slot: Slot(slot_num), width: 64, height: 64 });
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

fn symbolic_header() -> Vp9FrameHeader {
    let mut header = blank_header();
    let kind: u8 = kani::any();
    match kind % 4 {
        0 => {
            header.frame_type = FrameType::KeyFrame;
            header.refresh_frame_flags = kani::any();
        }
        1 => {
            header.frame_type = FrameType::NonKeyFrame;
            header.intra_only = true;
            header.refresh_frame_flags = kani::any();
        }
        2 => {
            header.frame_type = FrameType::NonKeyFrame;
            header.show_existing_frame = true;
            header.frame_to_show_map_idx = Some(kani::any::<u8>() & 7);
        }
        _ => {
            header.frame_type = FrameType::NonKeyFrame;
            header.ref_frame_idx =
                Some([kani::any::<u8>() & 7, kani::any::<u8>() & 7, kani::any::<u8>() & 7]);
            header.refresh_frame_flags = kani::any();
        }
    }
    header.show_frame = kani::any();
    header
}

#[kani::proof]
#[kani::unwind(10)]
fn vp9_dpb_begin_end_preserves_slot_contract() {
    let (mut dpb, mut live) = arbitrary_dpb_state();
    let mut events = Events::new();
    let header = symbolic_header();

    match dpb.begin(&header, &mut events) {
        Ok(fate) => {
            apply_events(&mut live, &events);
            check_dpb_matches_pool(&dpb, &live);
            if fate == Fate::Skip {
                kani::cover!(
                    header.show_existing_frame && !events.as_slice().is_empty(),
                    "show_existing_frame emitted live output"
                );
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
        Err(err) => {
            assert!(err == DpbError::MissingReference);
            assert!(events.as_slice().is_empty());
            check_dpb_matches_pool(&dpb, &live);
            kani::cover!(true, "missing reference rejected cleanly");
        }
    }
}

#[kani::proof]
#[kani::unwind(10)]
fn vp9_dpb_begin_abandon_preserves_slot_contract() {
    let (mut dpb, mut live) = arbitrary_dpb_state();
    let mut events = Events::new();
    let header = symbolic_header();

    if let Ok(fate) = dpb.begin(&header, &mut events) {
        apply_events(&mut live, &events);
        check_dpb_matches_pool(&dpb, &live);
        if fate != Fate::Skip {
            dpb.abandon(&header, &mut events);
            apply_events(&mut live, &events);
            assert!(dpb.awaits_key());
            check_dpb_matches_pool(&dpb, &live);
            kani::cover!(true, "abandoned frame emptied refreshed slots");
        }
    }
}

#[kani::proof]
#[kani::unwind(10)]
fn vp9_dpb_discard_and_drop_slots_release_every_live_slot_once() {
    let (mut dpb, mut live) = arbitrary_dpb_state();
    let mut events = Events::new();
    let had_live = live[0] || live[1] || live[2];

    if kani::any() {
        dpb.discard(&mut events);
        assert!(dpb.awaits_key());
    } else {
        dpb.drop_slots(&mut events);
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

#[kani::proof]
fn vp9_peek_shown_is_safe_and_matches_profile_bit_layout() {
    let bytes: [u8; 3] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= bytes.len());
    let slice = &bytes[..len];

    let shown = peek_shown(slice);
    if len == 0 {
        assert!(!shown);
    }
    if len >= 1 {
        let profile3 = ((slice[0] >> 4) & 3) == 3;
        let bit_at =
            |idx: usize| slice.get(idx / 8).is_some_and(|byte| (byte >> (7 - idx % 8)) & 1 == 1);
        let start = if profile3 { 5 } else { 4 };
        assert!(shown == (bit_at(start) || bit_at(start + 2)));
        kani::cover!(profile3 && shown, "profile 3 shown frame");
        kani::cover!(!profile3 && !shown, "non-profile-3 hidden frame");
    }
}

#[kani::proof]
#[kani::unwind(10)]
fn vp9_stream_state_qindex_and_filter_levels_stay_in_spec_range() {
    let mut state = StreamState::new();
    let mut header = blank_header();
    header.frame_type = if kani::any() { FrameType::KeyFrame } else { FrameType::NonKeyFrame };
    header.intra_only = kani::any();
    header.error_resilient_mode = kani::any();
    header.quantization.base_q_idx = kani::any();
    header.loop_filter.level = kani::any::<u8>() & 63;
    header.loop_filter.delta_enabled = kani::any();
    header.loop_filter.ref_deltas = [
        if kani::any() { Some(kani::any::<i8>().clamp(-63, 63)) } else { None },
        if kani::any() { Some(kani::any::<i8>().clamp(-63, 63)) } else { None },
        if kani::any() { Some(kani::any::<i8>().clamp(-63, 63)) } else { None },
        if kani::any() { Some(kani::any::<i8>().clamp(-63, 63)) } else { None },
    ];
    header.loop_filter.mode_deltas = [
        if kani::any() { Some(kani::any::<i8>().clamp(-63, 63)) } else { None },
        if kani::any() { Some(kani::any::<i8>().clamp(-63, 63)) } else { None },
    ];

    let seg_idx: usize = kani::any();
    kani::assume(seg_idx < MAX_SEGMENTS);
    header.segmentation.enabled = kani::any();
    header.segmentation.update_data = kani::any();
    header.segmentation.abs_or_delta_update = kani::any();
    header.segmentation.feature_enabled[seg_idx][SEG_LVL_ALT_Q] = kani::any();
    header.segmentation.feature_data[seg_idx][SEG_LVL_ALT_Q] = kani::any::<i16>().clamp(-255, 255);
    header.segmentation.feature_enabled[seg_idx][SEG_LVL_ALT_L] = kani::any();
    header.segmentation.feature_data[seg_idx][SEG_LVL_ALT_L] = kani::any::<i16>().clamp(-63, 63);

    state.fold(&header);

    let qindex = state.qindex(&header, seg_idx);
    assert!((0..=255).contains(&qindex));

    let levels = state.filter_levels(&header, seg_idx);
    assert!(levels[0][0] == levels[0][1]);
    let mut ref_idx = 0usize;
    while ref_idx < 4 {
        assert!(levels[ref_idx][0] <= MAX_LOOP_FILTER as u8);
        assert!(levels[ref_idx][1] <= MAX_LOOP_FILTER as u8);
        ref_idx += 1;
    }

    kani::cover!(header.loop_filter.level == 0, "loop filter off");
    kani::cover!(
        header.loop_filter.level > 0 && header.loop_filter.delta_enabled,
        "delta filtered"
    );
}
