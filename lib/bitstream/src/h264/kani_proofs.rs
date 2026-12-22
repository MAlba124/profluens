use super::*;
use profluens_codec_parsers::fixed::FixedList;

const POOL_SIZE: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PoolSlot {
    Free,
    Live { shown: bool, out: bool },
}

fn blank_sps(max_refs: u32, reorder: u32) -> Sps {
    Sps {
        profile_idc: 100,
        constraint_set3_flag: false,
        level_idc: 40,
        seq_parameter_set_id: 0,
        chroma_format_idc: 1,
        separate_colour_plane_flag: false,
        bit_depth_luma_minus8: 0,
        bit_depth_chroma_minus8: 0,
        log2_max_frame_num_minus4: 0,
        pic_order_cnt_type: 0,
        log2_max_pic_order_cnt_lsb_minus4: 0,
        delta_pic_order_always_zero_flag: false,
        offset_for_non_ref_pic: 0,
        offset_for_top_to_bottom_field: 0,
        offsets_for_ref_frame: Vec::new(),
        max_num_ref_frames: max_refs,
        gaps_in_frame_num_value_allowed_flag: false,
        pic_width_in_mbs_minus1: 1,
        pic_height_in_map_units_minus1: 1,
        frame_mbs_only_flag: true,
        mb_adaptive_frame_field_flag: false,
        direct_8x8_inference_flag: true,
        frame_crop_left: 0,
        frame_crop_right: 0,
        frame_crop_top: 0,
        frame_crop_bottom: 0,
        max_num_reorder_frames: Some(reorder),
        max_dec_frame_buffering: Some(16),
        colour: profluens_codec_parsers::color::vui_signal(&mut BitReader::new(&[])),
        sar: (0, 0),
        scaling: None,
    }
}

fn blank_sh() -> SliceHeader {
    SliceHeader {
        first_mb_in_slice: 0,
        slice_type: SliceType::P,
        pic_parameter_set_id: 0,
        frame_num: 0,
        field_pic_flag: false,
        bottom_field_flag: false,
        idr_pic_id: 0,
        is_idr: false,
        pic_order_cnt_lsb: 0,
        delta_pic_order_cnt_bottom: 0,
        delta_pic_order_cnt: [0; 2],
        num_ref_idx_l0_active_minus1: 0,
        num_ref_idx_l1_active_minus1: 0,
        ref_list_mods_l0: FixedList::default(),
        ref_list_mods_l1: FixedList::default(),
        cabac_init_idc: 0,
        slice_qp_delta: 0,
        disable_deblocking_filter_idc: 0,
        slice_alpha_c0_offset_div2: 0,
        slice_beta_offset_div2: 0,
        direct_spatial_mv_pred_flag: false,
        no_output_of_prior_pics_flag: false,
        long_term_reference_flag: false,
        adaptive_ref_pic_marking_mode_flag: false,
        mmco_ops: FixedList::default(),
        pred_weights: None,
        header_bits_in_rbsp: 0,
    }
}

fn arbitrary_dpb_state() -> (Dpb, [PoolSlot; POOL_SIZE]) {
    let mut dpb = Dpb::new();
    let mut pool = [PoolSlot::Free; POOL_SIZE];

    let max_refs: u8 = kani::any();
    kani::assume((1..=2).contains(&max_refs));
    let reorder: u8 = kani::any();
    kani::assume((1..=2).contains(&reorder));
    dpb.max_refs = max_refs;
    dpb.reorder = reorder;
    dpb.max_frame_num = 16;
    dpb.gop = 1;
    dpb.start = match kani::any::<u8>() % 3 {
        0 => Start::AwaitKey,
        1 => Start::Leading { poc: kani::any::<i8>() as i32 },
        _ => Start::Running,
    };

    let mut slot_idx = 0usize;
    while slot_idx < POOL_SIZE - 1 {
        let mode: u8 = kani::any();
        match mode % 4 {
            0 => {}
            1 => {
                if dpb.n_refs < max_refs {
                    let frame_num: u16 = kani::any::<u16>() & 15;
                    let poc: i32 = kani::any::<i8>() as i32;
                    let long_term = if kani::any() { Some(kani::any::<u8>() & 3) } else { None };
                    dpb.refs[dpb.n_refs as usize] = Ref {
                        slot: Slot(slot_idx as u16),
                        frame_num,
                        frame_num_wrap: i32::from(frame_num),
                        top_poc: poc,
                        bottom_poc: poc,
                        long_term,
                        non_existing: false,
                    };
                    dpb.n_refs += 1;
                    pool[slot_idx] = PoolSlot::Live { shown: false, out: false };
                }
            }
            2 => {
                if dpb.n_waiting < reorder {
                    let poc: i32 = kani::any::<i8>() as i32;
                    dpb.waiting[dpb.n_waiting as usize] =
                        Waiting { slot: Slot(slot_idx as u16), gop: 1, poc };
                    dpb.n_waiting += 1;
                    pool[slot_idx] = PoolSlot::Live { shown: true, out: false };
                }
            }
            _ => {
                if dpb.n_refs < max_refs && dpb.n_waiting < reorder {
                    let frame_num: u16 = kani::any::<u16>() & 15;
                    let poc: i32 = kani::any::<i8>() as i32;
                    let long_term = if kani::any() { Some(kani::any::<u8>() & 3) } else { None };
                    dpb.refs[dpb.n_refs as usize] = Ref {
                        slot: Slot(slot_idx as u16),
                        frame_num,
                        frame_num_wrap: i32::from(frame_num),
                        top_poc: poc,
                        bottom_poc: poc,
                        long_term,
                        non_existing: false,
                    };
                    dpb.n_refs += 1;
                    dpb.waiting[dpb.n_waiting as usize] =
                        Waiting { slot: Slot(slot_idx as u16), gop: 1, poc };
                    dpb.n_waiting += 1;
                    pool[slot_idx] = PoolSlot::Live { shown: true, out: false };
                }
            }
        }
        slot_idx += 1;
    }

    if dpb.n_refs > 0 {
        dpb.prev_ref_frame_num = Some(dpb.refs[dpb.n_refs as usize - 1].frame_num);
    }

    (dpb, pool)
}

fn apply_events(pool: &mut [PoolSlot; POOL_SIZE], events: &Events) {
    assert!(!events.overflowed());
    let slice = events.as_slice();
    let mut idx = 0usize;
    while idx < slice.len() {
        match slice[idx] {
            Event::Output(slot) => {
                let pos = slot.0 as usize;
                assert!(pos < POOL_SIZE);
                match &mut pool[pos] {
                    PoolSlot::Live { shown: true, out } if !*out => *out = true,
                    _ => {
                        assert!(false);
                    }
                }
            }
            Event::Release(slot) => {
                let pos = slot.0 as usize;
                assert!(pos < POOL_SIZE);
                assert!(pool[pos] != PoolSlot::Free);
                pool[pos] = PoolSlot::Free;
            }
        }
        idx += 1;
    }
}

fn check_dpb_matches_pool(dpb: &Dpb, pool: &[PoolSlot; POOL_SIZE]) {
    assert!((dpb.n_refs as usize) <= MAX_REFS);
    assert!((dpb.n_waiting as usize) <= MAX_WAITING);

    let mut slot_idx = 0usize;
    while slot_idx < POOL_SIZE {
        let slot = Slot(slot_idx as u16);
        let in_ref = dpb.is_ref(slot);
        let in_wait = dpb.waits(slot);
        let is_live = in_ref || in_wait;
        match pool[slot_idx] {
            PoolSlot::Free => {
                assert!(!is_live);
            }
            PoolSlot::Live { shown, out } => {
                assert!(is_live);
                if in_wait {
                    assert!(shown && !out);
                }
            }
        }
        slot_idx += 1;
    }
}

#[kani::proof]
#[kani::unwind(6)]
fn h264_dpb_idr_begin_preserves_slot_contract() {
    let (mut dpb, mut pool) = arbitrary_dpb_state();
    let sps = blank_sps(u32::from(dpb.max_refs), u32::from(dpb.reorder));
    let mut events = Events::new();

    let nal = Nal { ref_idc: 3, unit_type: hp::NAL_SLICE_IDR, start: 0, end: 0 };
    let mut sh = blank_sh();
    sh.is_idr = true;
    sh.slice_type = SliceType::I;
    sh.no_output_of_prior_pics_flag = kani::any();

    let res = dpb.begin(&sps, &nal, &sh, true, &mut events);
    assert!(res.is_ok());
    let Ok(pic) = res else { return };
    apply_events(&mut pool, &events);
    check_dpb_matches_pool(&dpb, &pool);
    assert!(dpb.n_refs == 0 && dpb.n_waiting == 0);
    assert!(pic.idr && pic.fate == Fate::Shown);

    kani::cover!(sh.no_output_of_prior_pics_flag, "IDR dropped prior waiting pics");
    kani::cover!(!sh.no_output_of_prior_pics_flag, "IDR flushed prior waiting pics");
}

#[kani::proof]
#[kani::unwind(8)]
fn h264_dpb_end_sliding_window_preserves_slot_contract() {
    let (mut dpb, mut pool) = arbitrary_dpb_state();
    let mut events = Events::new();

    let fate = match kani::any::<u8>() % 3 {
        0 => Fate::Skip,
        1 => Fate::Hidden,
        _ => Fate::Shown,
    };
    let poc = i32::from(kani::any::<i8>());
    let pic = Picture {
        fate,
        idr: kani::any(),
        reference: kani::any(),
        mmco5: kani::any(),
        frame_num: kani::any::<u16>() & 15,
        top_poc: poc,
        bottom_poc: poc,
        gop: 1,
        poc,
        key: false,
        key_now: kani::any(),
    };

    let mut sh = blank_sh();
    sh.long_term_reference_flag = kani::any();

    if fate == Fate::Skip {
        assert!(dpb.end(&pic, Slot(0), &sh, &mut events).is_ok());
        assert!(events.as_slice().is_empty());
        kani::cover!(true, "skip picture leaves DPB untouched");
    } else {
        let fresh = Slot((POOL_SIZE - 1) as u16);
        pool[fresh.0 as usize] = PoolSlot::Live { shown: fate == Fate::Shown, out: false };
        assert!(dpb.end(&pic, fresh, &sh, &mut events).is_ok());
        apply_events(&mut pool, &events);
        kani::cover!(fate == Fate::Shown && pic.reference, "shown reference stored and bumped");
        kani::cover!(fate == Fate::Hidden && !pic.reference, "hidden non-ref released immediately");
    }
    check_dpb_matches_pool(&dpb, &pool);
}

#[kani::proof]
#[kani::unwind(6)]
fn h264_dpb_mmco_and_store_preserve_slot_contract() {
    let (mut dpb, mut pool) = arbitrary_dpb_state();
    let mut events = Events::new();

    let op: u32 = u32::from(kani::any::<u8>() % 6) + 1;
    let arg1: u32 = match op {
        1 | 3 => u32::from(kani::any::<u8>() & 15),
        2 | 4 | 6 => u32::from(kani::any::<u8>() & 3),
        _ => 0,
    };
    let arg2: u32 = if op == 3 { u32::from(kani::any::<u8>() & 3) } else { 0 };

    let mut sh = blank_sh();
    sh.adaptive_ref_pic_marking_mode_flag = true;
    sh.mmco_ops.push(MmcoOp { op, arg1, arg2 });

    let poc = i32::from(kani::any::<i8>());
    let pic = Picture {
        fate: Fate::Hidden,
        idr: false,
        reference: true,
        mmco5: op == 5,
        frame_num: kani::any::<u16>() & 15,
        top_poc: poc,
        bottom_poc: poc,
        gop: 1,
        poc: if op == 5 { 0 } else { poc },
        key: false,
        key_now: false,
    };

    let fresh = Slot((POOL_SIZE - 1) as u16);
    pool[fresh.0 as usize] = PoolSlot::Live { shown: false, out: false };
    let stored = dpb.store(&pic, fresh, &sh, &mut events);
    if !stored {
        events.push(Event::Release(fresh));
    }
    apply_events(&mut pool, &events);
    check_dpb_matches_pool(&dpb, &pool);

    kani::cover!(op == 5, "MMCO 5 cleared refs and reset frame_num");
    kani::cover!(op == 6, "MMCO 6 marked current picture long-term");
}

#[kani::proof]
#[kani::unwind(6)]
fn h264_dpb_fill_gap_preserves_slot_contract() {
    let (mut dpb, mut pool) = arbitrary_dpb_state();
    kani::assume(dpb.n_refs > 0);
    let sps = blank_sps(u32::from(dpb.max_refs), u32::from(dpb.reorder));
    let mut events = Events::new();

    let prev = u32::from(dpb.prev_ref_frame_num.unwrap_or(0));
    let skip: u32 = u32::from(kani::any::<u8>() % 3) + 1;
    let mut sh = blank_sh();
    sh.frame_num = (prev + 1 + skip) & 15;

    dpb.fill_gap(&sps, &sh, &mut events);
    apply_events(&mut pool, &events);
    check_dpb_matches_pool(&dpb, &pool);
    kani::cover!(skip >= 2, "multi-frame gap filled without slot leak");
}

#[kani::proof]
#[kani::unwind(6)]
fn h264_dpb_discard_flush_and_bump_preserve_slot_contract() {
    let (mut dpb, mut pool) = arbitrary_dpb_state();
    let mut events = Events::new();
    let had_waiting = dpb.n_waiting > 0;
    let had_live = pool[0] != PoolSlot::Free || pool[1] != PoolSlot::Free;

    match kani::any::<u8>() % 3 {
        0 => {
            let bumped = dpb.bump_one(&mut events);
            assert!(bumped == had_waiting);
            apply_events(&mut pool, &events);
            check_dpb_matches_pool(&dpb, &pool);
            kani::cover!(bumped, "bump_one emitted smallest waiting slot");
        }
        1 => {
            dpb.flush(&mut events);
            apply_events(&mut pool, &events);
            assert!(dpb.n_waiting == 0);
            check_dpb_matches_pool(&dpb, &pool);
            kani::cover!(had_waiting, "flush emptied waiting queue");
        }
        _ => {
            dpb.discard(&mut events);
            apply_events(&mut pool, &events);
            assert!(dpb.n_refs == 0 && dpb.n_waiting == 0);
            let mut slot_idx = 0usize;
            while slot_idx < POOL_SIZE {
                assert!(pool[slot_idx] == PoolSlot::Free);
                slot_idx += 1;
            }
            kani::cover!(had_live, "discard released every live slot once");
        }
    }
}

#[kani::proof]
fn h264_wrap_and_start_state_machine_invariants() {
    let log2_mfn: u32 = kani::any();
    kani::assume((4..=16).contains(&log2_mfn));
    let max_frame_num: i32 = 1i32 << log2_mfn;
    let frame_num: u16 = kani::any();
    let cur: i32 = kani::any();
    kani::assume(i32::from(frame_num) < max_frame_num);
    kani::assume(cur >= 0 && cur < max_frame_num);

    let wrapped = wrap(frame_num, cur, max_frame_num);
    assert!(wrapped <= cur);
    assert!(wrapped > cur - max_frame_num);
    assert!(wrapped.rem_euclid(max_frame_num) == i32::from(frame_num));
    kani::cover!(wrapped < 0, "frame_num wrapped below zero");
    kani::cover!(wrapped >= 0, "frame_num did not wrap");
}

#[kani::proof]
#[kani::unwind(6)]
fn h264_list_modify_stays_in_bounds() {
    let mut refs = [Ref::EMPTY; 3];
    let n_refs: usize = kani::any();
    kani::assume(n_refs <= 3);
    let mut idx = 0usize;
    while idx < n_refs {
        refs[idx].frame_num = kani::any::<u16>() & 15;
        refs[idx].long_term = if kani::any() { Some(kani::any::<u8>() & 3) } else { None };
        idx += 1;
    }

    let mut initial = List::EMPTY;
    let mut init_idx = 0usize;
    while init_idx < n_refs {
        initial.push(init_idx as u8);
        init_idx += 1;
    }

    let mods = [
        RefListMod {
            op: u32::from(kani::any::<u8>() % 4),
            value: u32::from(kani::any::<u8>() & 15),
        },
        RefListMod {
            op: u32::from(kani::any::<u8>() % 4),
            value: u32::from(kani::any::<u8>() & 15),
        },
    ];
    let mod_len: usize = kani::any();
    kani::assume(mod_len <= mods.len());
    let cur = i32::from(kani::any::<u8>() & 15);

    let modified = initial.modify(&mods[..mod_len], &refs[..n_refs], cur, 16);
    let mut check_idx = 0usize;
    while check_idx < modified.as_slice().len() {
        let entry = modified.as_slice()[check_idx];
        assert!(entry == NO_REF || (entry as usize) < n_refs);
        check_idx += 1;
    }
    kani::cover!(mod_len == 2 && n_refs >= 2, "two ref list modifications applied");
}

#[kani::proof]
#[kani::unwind(8)]
fn h264_peek_helpers_never_panic() {
    let raw: [u8; 5] = kani::any();
    let raw_len: usize = kani::any();
    kani::assume(raw_len <= raw.len());
    let slice = &raw[..raw_len];

    if let Some(slice_ty) = peek_slice_type(slice) {
        assert!(slice_ty < 5);
        assert!(raw_len >= 2);
        kani::cover!(slice_ty == 2, "I slice detected");
    }
    let _ = peek_pps_id(slice);
    kani::cover!(raw_len < 2, "short slice returns None");
}
