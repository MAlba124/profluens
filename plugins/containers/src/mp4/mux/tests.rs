// Tests own their vectors.
#![allow(clippy::disallowed_methods)]

use super::*;

#[test]
fn opus_toc_gives_the_packet_duration() {
    // CELT 20 ms one frame, SILK 60 ms two frames, code 3 four CELT frames of 10 ms and 2.5 ms.
    assert_eq!(packet_samples(Hint::Opus, &[0xF8]), 960);
    assert_eq!(packet_samples(Hint::Opus, &[0x19]), 5760);
    assert_eq!(packet_samples(Hint::Opus, &[0xF3, 0x04]), 4 * 480);
    assert_eq!(packet_samples(Hint::Opus, &[0xE3, 0x04]), 4 * 120);
    assert_eq!(packet_samples(Hint::Opus, &[]), 0);
    assert_eq!(packet_samples(Hint::Opus, &[0xFB, 7]), 0, "140 ms, past what a packet holds");
}

#[test]
fn mpeg_audio_headers_give_samples_rate_and_channels() {
    assert_eq!(packet_samples(Hint::Mp3, &[0xFF, 0xFB, 0x90, 0x44]), 1152);
    assert_eq!(mp3_rate_channels(&[0xFF, 0xFB, 0x90, 0x44]), Some((44_100, 2)));
    assert_eq!(packet_samples(Hint::Mp3, &[0xFF, 0xF3, 0x90, 0xC4]), 576);
    assert_eq!(mp3_rate_channels(&[0xFF, 0xF3, 0x90, 0xC4]), Some((22_050, 1)));
    assert_eq!(packet_samples(Hint::Mp3, &[0x00, 0x00, 0x00, 0x00]), 0);
}

#[test]
fn flac_frame_headers_give_the_block_size() {
    assert_eq!(packet_samples(Hint::Flac, &[0xFF, 0xF8, 0xC9, 0x18, 0x00]), 4096);
    assert_eq!(packet_samples(Hint::Flac, &[0xFF, 0xF8, 0x79, 0x18, 0x05, 0x04, 0x7F]), 1152);
    assert_eq!(packet_samples(Hint::Flac, &[0xFF, 0xF8, 0x69, 0x18, 0x05, 0xFF]), 256);
    assert_eq!(packet_samples(Hint::Flac, &[0xFF, 0xF8, 0x69]), 0, "cut short");
    assert_eq!(packet_samples(Hint::Flac, &[0xFF, 0xF8, 0xC9, 0x18, 0x80]), 0, "no number");
    assert_eq!(packet_samples(Hint::Flac, &[0xFF, 0xF8, 0xC9, 0x18, 0xFF]), 0, "no number");
}

#[test]
fn adts_headers_give_an_audio_specific_config() {
    let adts = [0xFF, 0xF1, 0x4C, 0x80, 0x01, 0x3F, 0xFC];
    let (asc, rate, channels) = adts_config(&adts).unwrap();
    assert_eq!((asc, rate, channels), (vec![0x11, 0x90], 48_000, 2));
    assert_eq!(asc_rate_channels(&[0x11, 0x90]), (48_000, 2));
    assert!(adts_config(&[0x11, 0x90]).is_none());
    assert_eq!(aac_hint(&[0x11, 0x90], 48_000), Hint::Fixed(1024));
    // HE-AAC signalled implicitly, a 24 kHz core in a 48 kHz timescale.
    assert_eq!(aac_hint(&[0x13, 0x10], 48_000), Hint::Fixed(2048));
    // frameLengthFlag, 960 samples.
    assert_eq!(aac_hint(&[0x11, 0x94], 48_000), Hint::Fixed(960));
    assert_eq!(aac_hint(&[0x11, 0x90], 44_100), Hint::None, "no whole count of ticks");
}

mod spill {
    use super::*;
    use profluens_core::bus::Bus;
    use profluens_core::harness::{bare_ctx, set_sink_format};
    use profluens_core::time::Timestamp;

    fn rig() -> (Mp4Mux, Ctx) {
        let (tx, _bus) = Bus::channel();
        let mut ctx = bare_ctx(Pool::new(4096), tx, 1, 2);
        for pad in [SinkPad(0), SinkPad(1)] {
            set_sink_format(&mut ctx, pad, FixedFormat::new(FormatId(1)));
        }
        let mut mux = Mp4Mux::tracks(Mode::Fragmented, 2);
        mux.start(&mut ctx).unwrap();
        for lane in mux.lanes.iter_mut() {
            (lane.setup, lane.rate, lane.channels) = (Setup::Aac, 48_000, 2);
        }
        (mux, ctx)
    }

    fn send(mux: &mut Mp4Mux, ctx: &mut Ctx, lane: usize, bytes: &[u8], pts: u64) {
        let mut buf = ctx.alloc_exact(bytes.len()).unwrap();
        buf.memory.as_mut_full()[..bytes.len()].copy_from_slice(bytes);
        buf.memory.set_len(bytes.len());
        buf.pts = Timestamp::from_nanos(pts);
        mux.accept(ctx, lane, buf).unwrap();
        mux.step(ctx, false).unwrap();
    }

    /// 60 frames of 1024 samples on `lane`, past one audio fragment.
    fn frames(mux: &mut Mp4Mux, ctx: &mut Ctx, lane: usize) {
        for k in 0..60u64 {
            send(mux, ctx, lane, &[0x21, k as u8, 0x5A], k * 1024 * 1_000_000_000 / 48_000);
        }
    }

    #[test]
    fn the_spill_pool_lives_from_the_first_wait_to_the_init() {
        let (mut mux, mut ctx) = rig();
        send(&mut mux, &mut ctx, 0, &[0x11, 0x90], 0);
        frames(&mut mux, &mut ctx, 0);
        assert!(!mux.started && mux.spill.is_some(), "what waits on lane 1 is copied out");
        send(&mut mux, &mut ctx, 1, &[0x11, 0x90], 0);
        frames(&mut mux, &mut ctx, 1);
        assert!(mux.started, "the init is written");
        assert!(mux.spill.is_none(), "the spill pool goes with the init");
    }

    #[test]
    fn lanes_that_start_together_never_spill() {
        let (mut mux, mut ctx) = rig();
        send(&mut mux, &mut ctx, 0, &[0x11, 0x90], 0);
        send(&mut mux, &mut ctx, 1, &[0x11, 0x90], 0);
        frames(&mut mux, &mut ctx, 0);
        frames(&mut mux, &mut ctx, 1);
        assert!(mux.started, "the init is written");
        assert!(mux.spill.is_none(), "no spill pool was made");
    }

    /// One sample from `upstream` on the one lane, then the step of the pass that took it.
    fn feed(mux: &mut Mp4Mux, ctx: &mut Ctx, upstream: &Pool, bytes: &[u8], pts: u64) {
        let mut mem = upstream.try_acquire().unwrap();
        mem.as_mut_full()[..bytes.len()].copy_from_slice(bytes);
        mem.set_len(bytes.len());
        let mut buf = ctx.buffer_of(mem);
        buf.pts = Timestamp::from_nanos(pts);
        mux.accept(ctx, 0, buf).unwrap();
        mux.step_pass(ctx).unwrap();
    }

    /// One progressive AAC lane, its head taken from `upstream`.
    fn one_lane(upstream: &Pool) -> (Mp4Mux, Ctx) {
        let (tx, _bus) = Bus::channel();
        let mut ctx = bare_ctx(Pool::new(4096), tx, 1, 1);
        set_sink_format(&mut ctx, SinkPad(0), FixedFormat::new(FormatId(1)));
        let mut mux = Mp4Mux::tracks(Mode::Progressive, 1);
        mux.start(&mut ctx).unwrap();
        (mux.lanes[0].setup, mux.lanes[0].rate, mux.lanes[0].channels) = (Setup::Aac, 48_000, 2);
        feed(&mut mux, &mut ctx, upstream, &[0x11, 0x90], 0);
        (mux, ctx)
    }

    /// 21 ms frames `from..to`, far short of a 500 ms chunk.
    fn frames_upto(mux: &mut Mp4Mux, ctx: &mut Ctx, upstream: &Pool, from: u64, to: u64) {
        for index in from..to {
            let pts = index * 1024 * 1_000_000_000 / 48_000;
            feed(mux, ctx, upstream, &[0x21, index as u8, 0x5A], pts);
        }
    }

    #[test]
    fn a_short_upstream_pool_writes_what_is_held_without_a_copy() {
        const SLOTS: u32 = 16;
        assert_eq!(short_free(u64::from(SLOTS)), 4);
        assert_eq!((short_free(0), short_free(1), short_free(7), short_free(8)), (1, 1, 1, 2));
        let upstream = Pool::bounded(4096, SLOTS);
        let (mut mux, mut ctx) = one_lane(&upstream);
        frames_upto(&mut mux, &mut ctx, &upstream, 0, 11);
        assert_eq!(upstream.free_slots(), 5, "one past the short mark");
        assert_eq!(mux.held_bufs, 11, "the chunk still waits");
        assert!(!mux.started, "nothing written");
        frames_upto(&mut mux, &mut ctx, &upstream, 11, 12);
        assert_eq!(mux.held_bufs, 0, "at 4 free of 16 and 12 held the chunk is written early");
        assert!(mux.started, "the mdat is open");
        assert!(mux.spill.is_none(), "written as they came, no spill pool to copy into");
    }

    /// Slots out elsewhere, a sink's writes in flight, make the pool short with no stall near.
    #[test]
    fn a_pool_short_by_slots_the_mux_does_not_hold_waits_for_the_chunk() {
        const SLOTS: u32 = 16;
        let upstream = Pool::bounded(4096, SLOTS);
        let (mut mux, mut ctx) = one_lane(&upstream);
        let writes: Vec<Memory> = (0..6).map(|_| upstream.try_acquire().unwrap()).collect();
        frames_upto(&mut mux, &mut ctx, &upstream, 0, 7);
        assert_eq!(upstream.free_slots(), 3, "past the short mark");
        assert_eq!(mux.held_bufs, 7, "7 held, under half of 16, the chunk still waits");
        assert!(!mux.started, "nothing written");
        frames_upto(&mut mux, &mut ctx, &upstream, 7, 8);
        assert_eq!(mux.held_bufs, 0, "at 8 held, half of 16, the chunk is written early");
        drop(writes);
    }
}

use std::cell::Cell;

thread_local! {
    /// Makes `sample_copy` refuse, as a heap out of memory or a length past the exact cap does.
    pub(super) static REFUSE_SAMPLE_COPY: Cell<bool> = const { Cell::new(false) };
}

mod annexb {
    use super::*;
    use profluens_core::bus::Bus;
    use profluens_core::harness::{bare_ctx, set_sink_format};
    use profluens_core::time::Timestamp;

    const SPS: [u8; 23] = [
        0x67, 0x42, 0xC0, 0x0A, 0xD9, 0x02, 0x0D, 0xB0, 0x11, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00,
        0x00, 0x03, 0x00, 0x1E, 0x0F, 0x12, 0x26, 0x48,
    ];
    const PPS: [u8; 5] = [0x68, 0xCB, 0x83, 0xCB, 0x20];
    const IDR: [u8; 5] = [0x65, 0x88, 0x84, 0x00, 0x21];
    const P_SLICE: [u8; 4] = [0x41, 0x9A, 0x02, 0x03];

    /// Each NAL behind a start code of `code` bytes.
    fn unit(code: usize, nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&[0, 0, 0, 1][4 - code..]);
            out.extend_from_slice(nal);
        }
        out
    }

    fn send(mux: &mut Mp4Mux, ctx: &mut Ctx, bytes: &[u8], pts: u64) -> Result<(), MuxError> {
        let mut buf = ctx.alloc_exact(bytes.len()).unwrap();
        buf.memory.as_mut_full()[..bytes.len()].copy_from_slice(bytes);
        buf.memory.set_len(bytes.len());
        buf.pts = Timestamp::from_nanos(pts);
        if pts != 0 {
            buf.flags |= BufferFlags::DELTA;
        }
        mux.accept(ctx, 0, buf)
    }

    #[test]
    fn an_hevc_track_is_as_large_as_the_sps_its_record_holds() {
        use profluens_codec_parsers::fixture::{
            HEVC_IDR, HEVC_PPS, HEVC_SPS, HEVC_VPS, hevc_sps_sized,
        };
        let replaced = hevc_sps_sized(0, (128, 64), &[(4, 2)]);
        let held = profluens_codec_parsers::config::hevc_sps(&HEVC_SPS).unwrap();
        let old = profluens_codec_parsers::config::hevc_sps(&replaced).unwrap();
        assert_ne!((held.width, held.height), (old.width, old.height));
        let sets: [&[u8]; 3] = [&HEVC_VPS, &HEVC_SPS, &HEVC_PPS];
        let twice: [&[u8]; 5] = [&HEVC_VPS, &replaced, &HEVC_SPS, &HEVC_PPS, &HEVC_IDR];
        for (name, units) in [
            ("sets ahead of the picture", vec![unit(4, &sets), unit(4, &[&HEVC_IDR])]),
            ("a set sent twice", vec![unit(4, &twice)]),
        ] {
            let (tx, _bus) = Bus::channel();
            let mut ctx = bare_ctx(Pool::new(4096), tx, 1, 1);
            set_sink_format(&mut ctx, SinkPad(0), FixedFormat::new(FormatId(1)));
            let mut mux = Mp4Mux::tracks(Mode::Progressive, 1);
            mux.start(&mut ctx).unwrap();
            mux.lanes[0].setup = Setup::AnnexB(ParamSets::new(NalCodec::H265));
            for bytes in &units {
                send(&mut mux, &mut ctx, bytes, 0).unwrap();
            }
            let head = mux.lanes[0].head.as_ref().unwrap();
            assert_eq!((head.width, head.height), (held.width, held.height), "{name}");
        }
    }

    /// One progressive H.264 lane past its first picture.
    fn rig() -> (Mp4Mux, Ctx) {
        let (tx, _bus) = Bus::channel();
        let mut ctx = bare_ctx(Pool::new(4096), tx, 1, 1);
        set_sink_format(&mut ctx, SinkPad(0), FixedFormat::new(FormatId(1)));
        let mut mux = Mp4Mux::tracks(Mode::Progressive, 1);
        mux.start(&mut ctx).unwrap();
        mux.lanes[0].setup = Setup::AnnexB(ParamSets::new(NalCodec::H264));
        send(&mut mux, &mut ctx, &unit(4, &[&SPS, &PPS, &IDR]), 0).unwrap();
        assert_eq!(mux.held_bufs, 1, "the first picture is held");
        (mux, ctx)
    }

    #[test]
    fn a_refused_picture_copy_fails_the_run_and_lone_sets_stay_quiet() {
        let (mut mux, mut ctx) = rig();
        send(&mut mux, &mut ctx, &unit(4, &[&SPS, &PPS]), 40_000_000).unwrap();
        send(&mut mux, &mut ctx, &unit(3, &[&SPS, &PPS]), 40_000_000).unwrap();
        assert_eq!(mux.held_bufs, 1, "parameter sets alone are no sample and no failure");

        send(&mut mux, &mut ctx, &unit(3, &[&P_SLICE]), 40_000_000).unwrap();
        assert_eq!(mux.held_bufs, 2, "a picture behind a 3 byte start code is copied");
        let held = mux.lanes[0].queue.back().and_then(|held| held.mem.as_ref()).unwrap();
        assert_eq!(held.data(), [&[0, 0, 0, 4][..], &P_SLICE].concat());

        REFUSE_SAMPLE_COPY.set(true);
        let sets = send(&mut mux, &mut ctx, &unit(3, &[&SPS, &PPS]), 80_000_000);
        let refused = send(&mut mux, &mut ctx, &unit(3, &[&P_SLICE]), 80_000_000);
        REFUSE_SAMPLE_COPY.set(false);
        assert_eq!(sets, Ok(()), "lone sets need no copy and stay quiet");
        assert_eq!(refused, Err(MuxError::SampleRefused { pad: 0, len: 4 + P_SLICE.len() }));
        assert_eq!(mux.held_bufs, 2, "nothing went in behind the refused picture");
    }

    /// Picture `index` in a slot of `upstream`, 40 ms apart, with no pass after it.
    fn feed(mux: &mut Mp4Mux, ctx: &mut Ctx, upstream: &Pool, bytes: &[u8], index: u64) {
        let mut memory = upstream.try_acquire().unwrap();
        memory.as_mut_full()[..bytes.len()].copy_from_slice(bytes);
        memory.set_len(bytes.len());
        let mut buf = ctx.buffer_of(memory);
        buf.pts = Timestamp::from_nanos(index * 40_000_000);
        if index != 0 {
            buf.flags |= BufferFlags::DELTA;
        }
        mux.accept(ctx, 0, buf).unwrap();
    }

    /// A picture with a 3 byte start code is copied, one with only 4 byte codes is rewritten in
    /// place. A copy as the newest sample, on the heap or in the mux's own pool, hides none of
    /// the samples before it that hold the upstream pool short.
    #[test]
    fn a_copied_newest_picture_hides_no_upstream_slot() {
        const SLOTS: u32 = 16;
        let upstream = Pool::bounded(8192, SLOTS);
        for (copy_len, pooled) in [(6000usize, false), (2000, true)] {
            let (tx, _bus) = Bus::channel();
            let mut ctx = bare_ctx(Pool::new(4096), tx, 1, 1);
            set_sink_format(&mut ctx, SinkPad(0), FixedFormat::new(FormatId(1)));
            let mut mux = Mp4Mux::tracks(Mode::Progressive, 1);
            mux.start(&mut ctx).unwrap();
            mux.lanes[0].setup = Setup::AnnexB(ParamSets::new(NalCodec::H264));
            feed(&mut mux, &mut ctx, &upstream, &unit(4, &[&SPS, &PPS, &IDR]), 0);
            for index in 1..12 {
                feed(&mut mux, &mut ctx, &upstream, &unit(4, &[&P_SLICE]), index);
            }
            assert_eq!(upstream.free_slots(), 4, "at the short mark");
            let mut slice = vec![0x5A; copy_len];
            slice[0] = 0x41;
            feed(&mut mux, &mut ctx, &upstream, &unit(3, &[&slice]), 12);
            let newest = mux.lanes[0].queue.back().and_then(|held| held.mem.as_ref()).unwrap();
            assert_eq!(newest.pool_id().is_some(), pooled, "a copy of {copy_len} bytes");
            assert_eq!(mux.held_bufs, 13, "{copy_len} byte copy: 480 ms, short of a chunk");
            mux.step_pass(&mut ctx).unwrap();
            assert_eq!(mux.held_bufs, 0, "{copy_len} byte copy: the 12 upstream samples count");
            assert_eq!(upstream.free_slots(), SLOTS, "{copy_len} byte copy: every slot back");
        }
    }
}
