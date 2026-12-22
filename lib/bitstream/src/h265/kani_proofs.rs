use super::*;
use profluens_codec_parsers::fixed::FixedList;

const POOL_SIZE: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PoolSlot {
    Free,
    Live { shown: bool, out: bool },
}

fn blank_sh() -> SliceHeader {
    SliceHeader {
        first_slice_segment_in_pic_flag: true,
        no_output_of_prior_pics_flag: false,
        pps_id: 0,
        dependent_slice_segment_flag: false,
        slice_segment_address: 0,
        slice_type: hp::SliceType::I,
        pic_output_flag: true,
        pic_order_cnt_lsb: 0,
        st_rps: hp::ShortTermRps::default(),
        st_rps_bits: 0,
        long_term_refs: FixedList::default(),
        slice_temporal_mvp_enabled_flag: false,
        slice_sao_luma_flag: false,
        slice_sao_chroma_flag: false,
        num_ref_idx_l0_active_minus1: 0,
        num_ref_idx_l1_active_minus1: 0,
        ref_list_mods: hp::RefListMods::default(),
        mvd_l1_zero_flag: false,
        cabac_init_flag: false,
        collocated_from_l0_flag: true,
        collocated_ref_idx: 0,
        pred_weights: None,
        five_minus_max_num_merge_cand: 0,
        slice_qp_delta: 0,
        slice_cb_qp_offset: 0,
        slice_cr_qp_offset: 0,
        cu_chroma_qp_offset_enabled_flag: false,
        deblocking_filter_override_flag: false,
        slice_deblocking_filter_disabled_flag: false,
        slice_beta_offset_div2: 0,
        slice_tc_offset_div2: 0,
        slice_loop_filter_across_slices_enabled_flag: false,
        num_entry_point_offsets: 0,
        slice_data_byte_offset: 0,
        num_emu_prev_bytes: 0,
    }
}

fn arbitrary_dpb_state() -> (Dpb, [PoolSlot; POOL_SIZE]) {
    let mut dpb = Dpb::new();
    let mut pool = [PoolSlot::Free; POOL_SIZE];

    let reorder: u8 = kani::any();
    kani::assume(reorder <= 2);
    let dpb_size: u8 = kani::any();
    kani::assume((1..=3).contains(&dpb_size));
    dpb.reorder = reorder;
    dpb.dpb_size = dpb_size;
    dpb.gop = 1;
    dpb.awaiting_irap = kani::any();
    dpb.after_eos = kani::any();
    dpb.skip_rasl = kani::any();
    dpb.lead = match kani::any::<u8>() % 3 {
        0 => Lead::Off,
        1 => Lead::Flushed,
        _ => Lead::Out(1, kani::any::<i8>() as i32),
    };

    let mut slot_idx = 0usize;
    while slot_idx < POOL_SIZE - 1 {
        let mode: u8 = kani::any();
        match mode % 4 {
            0 => {}
            1 => {
                let poc: i32 = kani::any::<i8>() as i32;
                dpb.refs[dpb.n_refs as usize] = Ref {
                    slot: Slot(slot_idx as u16),
                    poc,
                    long_term: kani::any(),
                    set: RpsSet::Foll,
                };
                dpb.n_refs += 1;
                pool[slot_idx] = PoolSlot::Live { shown: false, out: false };
            }
            2 => {
                let poc: i32 = kani::any::<i8>() as i32;
                dpb.waiting[dpb.n_waiting as usize] =
                    Waiting { slot: Slot(slot_idx as u16), gop: 1, poc, latency: 0 };
                dpb.n_waiting += 1;
                pool[slot_idx] = PoolSlot::Live { shown: true, out: false };
            }
            _ => {
                let poc: i32 = kani::any::<i8>() as i32;
                dpb.refs[dpb.n_refs as usize] = Ref {
                    slot: Slot(slot_idx as u16),
                    poc,
                    long_term: kani::any(),
                    set: RpsSet::Foll,
                };
                dpb.n_refs += 1;
                dpb.waiting[dpb.n_waiting as usize] =
                    Waiting { slot: Slot(slot_idx as u16), gop: 1, poc, latency: 0 };
                dpb.n_waiting += 1;
                pool[slot_idx] = PoolSlot::Live { shown: true, out: false };
            }
        }
        slot_idx += 1;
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
    assert!((dpb.n_refs as usize) <= MAX_DPB);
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
fn h265_dpb_irap_begin_preserves_slot_contract() {
    let (mut dpb, mut pool) = arbitrary_dpb_state();
    let seq =
        Seq { max_poc_lsb: 16, reorder: dpb.reorder, max_latency: None, dpb_size: dpb.dpb_size };
    let mut events = Events::new();

    const IRAP_TYPES: [u8; 3] = [hp::NAL_IDR_W_RADL, hp::NAL_IDR_N_LP, hp::NAL_CRA_NUT];
    let pick: usize = kani::any();
    kani::assume(pick < IRAP_TYPES.len());
    let nal = Nal { nal_type: IRAP_TYPES[pick], temporal_id: 0, start: 0, end: 0 };

    let mut sh = blank_sh();
    sh.pic_order_cnt_lsb = u32::from(kani::any::<u8>() & 15);
    sh.pic_output_flag = kani::any();
    sh.no_output_of_prior_pics_flag = kani::any();

    let res = dpb.begin(&seq, &nal, &sh, false, &mut events);
    assert!(res.is_ok());
    let Ok(pic) = res else { return };
    apply_events(&mut pool, &events);
    check_dpb_matches_pool(&dpb, &pool);
    assert!(pic.irap);

    kani::cover!(pic.no_rasl_output, "IRAP with NoRaslOutputFlag");
    kani::cover!(!pic.no_rasl_output, "CRA without NoRaslOutputFlag");
}

#[kani::proof]
#[kani::unwind(6)]
fn h265_dpb_end_preserves_slot_contract() {
    let (mut dpb, mut pool) = arbitrary_dpb_state();
    let mut events = Events::new();

    let fate = match kani::any::<u8>() % 3 {
        0 => Fate::Skip,
        1 => Fate::Hidden,
        _ => Fate::Shown,
    };
    let pic = Picture {
        fate,
        poc: i32::from(kani::any::<i8>()),
        gop: 1,
        irap: kani::any(),
        no_rasl_output: kani::any(),
        sets: CurrSets::EMPTY,
        key_now: kani::any(),
    };

    if fate == Fate::Skip {
        assert!(dpb.end(&pic, Slot(0), &mut events).is_ok());
        assert!(events.as_slice().is_empty());
        kani::cover!(true, "skip picture leaves DPB untouched");
    } else {
        let fresh = Slot((POOL_SIZE - 1) as u16);
        pool[fresh.0 as usize] = PoolSlot::Live { shown: fate == Fate::Shown, out: false };
        assert!(dpb.end(&pic, fresh, &mut events).is_ok());
        apply_events(&mut pool, &events);
        kani::cover!(fate == Fate::Shown && pic.irap, "shown IRAP stored and bumped");
        kani::cover!(fate == Fate::Hidden, "hidden picture stored without output");
    }
    check_dpb_matches_pool(&dpb, &pool);
}

#[kani::proof]
#[kani::unwind(6)]
fn h265_dpb_rps_mark_and_drop_preserve_slot_contract() {
    let (mut dpb, mut pool) = arbitrary_dpb_state();
    let mut events = Events::new();
    let cur_poc = i32::from(kani::any::<i8>());

    let mut sh = blank_sh();
    if kani::any() {
        sh.st_rps.delta_poc_s0.push(i32::from(kani::any::<i8>()));
        sh.st_rps.used_s0.push(kani::any());
    }
    if kani::any() {
        sh.long_term_refs.push(hp::LongTermRef {
            poc_lsb: u32::from(kani::any::<u8>() & 15),
            used_by_curr_pic: kani::any(),
            delta_poc_msb_present: false,
            delta_poc_msb_cycle: 0,
        });
    }

    let complete = dpb.mark(&sh, cur_poc, 16);
    dpb.drop_refs(|entry| entry.set != RpsSet::None, &mut events);
    apply_events(&mut pool, &events);
    check_dpb_matches_pool(&dpb, &pool);

    kani::cover!(complete, "all used RPS entries found");
    kani::cover!(!complete, "missing used RPS entry reported");
}

#[kani::proof]
#[kani::unwind(6)]
fn h265_dpb_discard_flush_drop_and_bump_preserve_slot_contract() {
    let (mut dpb, mut pool) = arbitrary_dpb_state();
    let mut events = Events::new();
    let had_waiting = dpb.n_waiting > 0;
    let had_live = pool[0] != PoolSlot::Free || pool[1] != PoolSlot::Free;

    match kani::any::<u8>() % 4 {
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
        2 => {
            dpb.drop_output(&mut events);
            apply_events(&mut pool, &events);
            assert!(dpb.n_waiting == 0);
            check_dpb_matches_pool(&dpb, &pool);
            kani::cover!(had_waiting, "drop_output dropped waiting slots");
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
#[kani::unwind(18)]
fn h265_poc_lt_target_and_build_list_invariants() {
    let mut poc_state = PocState { prev_lsb: kani::any::<u8>() as i32 & 15, prev_msb: 0 };
    let max_poc_lsb = 16i32;
    let poc_lsb = u32::from(kani::any::<u8>() & 15);
    let nal_type: u8 = kani::any::<u8>() & 63;
    let temporal_id: u8 = kani::any::<u8>() & 7;
    let irap_no_rasl: bool = kani::any();
    let poc = poc_state.compute(max_poc_lsb, poc_lsb, nal_type, temporal_id, irap_no_rasl);
    if irap_no_rasl {
        assert!(poc == poc_lsb as i32);
    }

    let lt = hp::LongTermRef {
        poc_lsb,
        used_by_curr_pic: true,
        delta_poc_msb_present: true,
        delta_poc_msb_cycle: kani::any(),
    };
    let target = lt_target(&lt, poc, max_poc_lsb);
    assert!(target.rem_euclid(i64::from(max_poc_lsb)) == i64::from(poc_lsb));

    let mut sets = CurrSets::default();
    let n_before: u8 = kani::any::<u8>() % 3;
    let n_after: u8 = kani::any::<u8>() % 3;
    let n_lt: u8 = kani::any::<u8>() % 2;
    let mut idx = 0u8;
    while idx < n_before {
        sets.before[idx as usize] = idx;
        idx += 1;
    }
    sets.n_before = n_before;
    let mut after_idx = 0u8;
    while after_idx < n_after {
        sets.after[after_idx as usize] = n_before + after_idx;
        after_idx += 1;
    }
    sets.n_after = n_after;
    if n_lt == 1 {
        sets.lt[0] = n_before + n_after;
        sets.n_lt = 1;
    }

    let total = sets.total();
    let active: usize = (kani::any::<u8>() as usize % MAX_LIST) + 1;
    let mods: [u32; 4] = [kani::any(), kani::any(), kani::any(), kani::any()];
    let use_mods: bool = kani::any();
    let list_idx = usize::from(kani::any::<bool>());
    let mut out = [0u8; MAX_LIST];
    build_list(&sets, list_idx, active, use_mods.then_some(&mods[..]), &mut out);

    let mut pos = 0usize;
    while pos < MAX_LIST {
        if pos < active && total > 0 {
            assert!((out[pos] as usize) < total);
        } else {
            assert!(out[pos] == NO_REF);
        }
        pos += 1;
    }

    kani::cover!(total == 0, "empty RPS produces all NO_REF");
    kani::cover!(total > 0 && use_mods, "modified reference list stays in bounds");
}

#[kani::proof]
#[kani::unwind(8)]
fn h265_peek_helpers_never_panic() {
    let raw: [u8; 5] = kani::any();
    let raw_len: usize = kani::any();
    kani::assume(raw_len <= raw.len());
    let slice = &raw[..raw_len];

    let _ = peek_pps_id(slice, kani::any());
    let _ = peek_no_output_of_prior_pics(slice);
    kani::cover!(raw_len < 3, "short slice returns None");
    kani::cover!(raw_len >= 3, "header peeked without panic");
}
