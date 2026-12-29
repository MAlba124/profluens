//! Presentation stamps for the video of an AVI, and of a Matroska track that took its codec and its
//! times from one. AVI places a chunk by its index alone, in decode order, so a stream with
//! B-frames presents out of it. Each unit keeps its place in decode order and is stamped with the
//! slot of the unit at its place in presentation order, the k-th picture shown takes the k-th
//! earliest chunk time. DivX and XviD packed B-frames are unpacked first, the
//! second VOP of a packed chunk takes the place and the time of the chunk after it, the
//! placeholder N-VOP that chunk holds is dropped.

use std::collections::VecDeque;

use profluens_codec_parsers::annexb::start_code;
use profluens_codec_parsers::bits::{BitReader, de_emulate};
use profluens_codec_parsers::h264parse::{self, Nal, PocState, Pps, Sps};
use profluens_codec_parsers::h265parse;
use profluens_core::buffer::BufferFlags;

/// How a stream's presentation order follows from its units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// MPEG-4 part 2, a B-VOP shows as it is decoded, an I, P or S VOP once the next of them is.
    Vop,
    /// MPEG-1 and MPEG-2, as MPEG-4 part 2 by the picture_coding_type.
    Picture,
    /// H.264 by picture order count, the lowest waiting shows once more than the reorder depth
    /// wait, an IDR shows all before it first.
    Poc,
    /// HEVC the same way, an IRAP picture that starts a coded video sequence shows all before it.
    HevcPoc,
}

impl Order {
    pub fn of(family: &str) -> Option<Self> {
        match family {
            "mpeg4/asp" => Some(Self::Vop),
            "mpeg1" | "mpeg2" => Some(Self::Picture),
            "h264/annexb" => Some(Self::Poc),
            "h265/annexb" => Some(Self::HevcPoc),
            _ => None,
        }
    }
}

/// What becomes of a chunk's bytes, in the order given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    /// Bytes `from..to` of the chunk are the next unit, a key where the chunk is one.
    Unit { from: usize, to: usize },
    /// The stashed B-VOP is the next unit, never a key.
    Unstash,
    /// Bytes `from..to` wait as the stash for the chunk that holds their place.
    Stash { from: usize, to: usize },
    /// The stash goes, the placeholder holding its place never came.
    Drop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Vop {
    I,
    P,
    B,
    S,
}

/// VOPs a chunk holds that are looked at, a packed one holds two.
const MOST_VOPS: usize = 3;

/// Units held at most, past it the oldest shows at once. A real stream holds a B-frame run and
/// a reorder depth of 16 frames each, a unit a field. A corrupt one could hold the first unit
/// for good.
pub const MOST_HELD: usize = 64;

/// A picture not shown.
#[derive(Clone, Copy)]
struct Waiting {
    /// Its IDR epoch and POC, it shows by them.
    epoch: u32,
    poc: i32,
    /// Its decode index and that of the first field of its frame, itself where it is that or a
    /// frame.
    idx: u64,
    frame: u64,
}

/// A field a unit was, the next unit may be the other one of its frame.
#[derive(Clone, Copy)]
struct Field {
    /// The frame_num, for MPEG-2 the temporal_reference, both fields have the same.
    num: u32,
    bottom: bool,
}

/// A picture ordered by its POC.
struct Coded {
    epoch: u32,
    poc: i32,
    /// The reorder depth, in frames.
    reorder: usize,
    /// The second field of the frame the unit before began.
    second: bool,
}

/// The stamps of one video stream's units.
pub struct Retime {
    order: Order,
    /// Per unit not yet out, decode order, its stamp once shown.
    stamps: VecDeque<Option<u64>>,
    /// Chunk times of the units not yet shown, the earliest first. A muxer that wrote
    /// presentation times gives them out of order, each picture then gets its own back.
    slots: VecDeque<u64>,
    /// Decode index of the first of `stamps`, and of the next unit.
    base: u64,
    next: u64,
    /// The last slot taken, a unit shown with none left follows it by `step`.
    last: Option<u64>,
    /// The last chunk time given.
    last_in: Option<u64>,
    /// How far chunks are apart, the last two where the stream states nothing.
    step: u64,
    stated: bool,
    /// Bits of vop_time_increment, from the last VOL.
    time_bits: Option<u32>,
    stashed: bool,
    /// Pictures not shown, the next to show first. Without a POC it is the last I, P or S one,
    /// both its fields where they are units of their own.
    waiting: Vec<Waiting>,
    /// The last picture's field when it was the first of its frame, and that frame.
    field: Option<Field>,
    frame: u64,
    epoch: u32,
    /// A memory_management_control_operation 5 ended the epoch, the next picture starts one.
    mmco5: bool,
    poc: PocState,
    sps: Vec<Sps>,
    pps: Vec<Pps>,
    nals: Vec<Nal>,
    hevc: Hevc,
}

/// What orders an HEVC stream's pictures.
#[derive(Default)]
struct Hevc {
    poc: h265parse::PocState,
    sps: Vec<h265parse::Sps>,
    pps: Vec<h265parse::Pps>,
    nals: Vec<h265parse::Nal>,
    /// No picture since an end of sequence, the next is ordered behind all before it.
    fresh: bool,
}

impl Retime {
    /// A stream of `order` whose chunks are `step` ns apart, 0 when it does not say, `head` its
    /// codec head, a VOL or parameter sets, in band ones are read as they come.
    // Cold path, once per stream.
    #[allow(clippy::disallowed_methods)]
    pub fn new(order: Order, step: u64, head: &[u8]) -> Self {
        let mut r = Self {
            order,
            stamps: VecDeque::with_capacity(MOST_HELD + 4),
            slots: VecDeque::with_capacity(MOST_HELD + 4),
            base: 0,
            next: 0,
            last: None,
            last_in: None,
            step,
            stated: step > 0,
            time_bits: None,
            stashed: false,
            waiting: Vec::with_capacity(MOST_HELD + 4),
            field: None,
            frame: 0,
            epoch: 0,
            mmco5: false,
            poc: PocState::new(),
            sps: Vec::new(),
            pps: Vec::new(),
            nals: Vec::with_capacity(16),
            hevc: Hevc::default(),
        };
        match order {
            Order::Vop => r.time_bits = starts(head).2.and_then(|at| vol_time_bits(head, at)),
            _ => r.take_sets(head),
        }
        r
    }

    /// Parameter sets found apart from the units, as in band ones.
    pub fn take_sets(&mut self, sets: &[u8]) {
        match self.order {
            Order::Vop | Order::Picture => {}
            Order::Poc => self.param_sets(sets),
            Order::HevcPoc => self.hevc_param_sets(sets),
        }
    }

    /// Forgets the units of the run before a seek, the parameter sets and the VOL stay.
    pub fn reset(&mut self) {
        self.stamps.clear();
        self.slots.clear();
        (self.base, self.next, self.last, self.last_in) = (0, 0, None, None);
        self.stashed = false;
        self.waiting.clear();
        (self.field, self.frame) = (None, 0);
        (self.epoch, self.mmco5) = (0, false);
        self.poc.reset();
        self.hevc.poc.reset();
    }

    /// Units given and not yet out.
    pub fn held(&self) -> usize {
        self.stamps.len()
    }

    /// The chunk `data` at `slot` ns, what becomes of its bytes onto `acts`.
    pub fn chunk(&mut self, data: &[u8], slot: u64, acts: &mut Vec<Act>) {
        match self.order {
            Order::Vop => self.vop_chunk(data, slot, acts),
            Order::Picture => {
                acts.push(Act::Unit { from: 0, to: data.len() });
                // no picture to order by, it shows as decoded
                let (kind, field) = picture_kind(data).unwrap_or((Vop::B, None));
                let second = self.second_field(field);
                self.decoded(slot, Some(kind), second);
            }
            Order::Poc | Order::HevcPoc => self.poc_chunk(data, slot, acts),
        }
        if self.stamps.len() > MOST_HELD {
            self.show_front();
        }
    }

    /// The first unit not yet out shows now if it waits, a held queue that must drain.
    pub fn show_front(&mut self) {
        if self.stamps.front() != Some(&None) {
            return;
        }
        let idx = self.base;
        self.waiting.retain(|waits| waits.idx != idx);
        self.show(idx);
    }

    /// The stamp of the first unit not yet out once it is shown.
    pub fn peek(&self) -> Option<u64> {
        *self.stamps.front()?
    }

    /// The stamp of the first unit not yet out once it is shown, which then is out.
    pub fn take(&mut self) -> Option<u64> {
        let stamp = (*self.stamps.front()?)?;
        self.stamps.pop_front();
        self.base += 1;
        Some(stamp)
    }

    /// The slot a step behind the last chunk's.
    fn follows(&self) -> u64 {
        self.last_in.map_or(0, |last| last.saturating_add(self.step))
    }

    /// Every unit not yet out shows now.
    fn show_all(&mut self) {
        self.show_waiting(0);
    }

    /// The stream ended, every unit is shown, a stash left goes as a unit onto `acts`.
    pub fn finish(&mut self, acts: &mut Vec<Act>) {
        if std::mem::take(&mut self.stashed) {
            acts.push(Act::Unstash);
            let slot = self.follows();
            self.decoded(slot, Some(Vop::B), false);
        }
        self.show_all();
    }

    fn vop_chunk(&mut self, data: &[u8], slot: u64, acts: &mut Vec<Act>) {
        let (vops, n, vol) = starts(data);
        if let Some(bits) = vol.and_then(|at| vol_time_bits(data, at)) {
            self.time_bits = Some(bits);
        }
        let kind = |at: usize| match data.get(at + 4).map(|b| b >> 6) {
            Some(0) => Vop::I,
            Some(2) => Vop::B,
            Some(3) => Vop::S,
            _ => Vop::P,
        };
        match n {
            // a DivX placeholder, a stuffing byte, holds a stashed B-VOP's place
            0 if self.stashed => {
                self.stashed = false;
                acts.push(Act::Unstash);
                self.decoded(slot, Some(Vop::B), false);
            }
            0 if data.len() <= 1 => {}
            // no VOP to order by, it goes as it came and shows as decoded
            0 => {
                acts.push(Act::Unit { from: 0, to: data.len() });
                self.decoded(slot, Some(Vop::B), false);
            }
            1 => {
                let coded = self.coded(data, vops[0]);
                if self.stashed {
                    acts.push(Act::Unstash);
                    self.decoded(slot, Some(Vop::B), false);
                    // a packed stream's next B-VOP waits a chunk in turn, an N-VOP ends it
                    match coded {
                        true => acts.push(Act::Stash { from: 0, to: data.len() }),
                        false => self.stashed = false,
                    }
                    return;
                }
                // not coded, the picture before shows on
                if !coded {
                    return;
                }
                let k = kind(vops[0]);
                acts.push(Act::Unit { from: 0, to: data.len() });
                self.decoded(slot, Some(k), false);
            }
            _ => {
                if self.stashed {
                    acts.push(Act::Drop);
                }
                let k = kind(vops[0]);
                acts.push(Act::Unit { from: 0, to: vops[1] });
                self.decoded(slot, Some(k), false);
                acts.push(Act::Stash { from: vops[1], to: data.len() });
                self.stashed = true;
            }
        }
    }

    /// Whether the VOP at `at` is coded, vop_coded (ISO/IEC 14496-2 6.2.5). Without a VOL to
    /// size its time increment, an N-VOP is told by its few bytes.
    fn coded(&self, data: &[u8], at: usize) -> bool {
        let Some(bits) = self.time_bits else {
            return data.len() - at > 7;
        };
        let mut r = BitReader::new(&data[at + 4..]);
        r.u(2);
        let mut seconds = 0;
        while r.flag() {
            seconds += 1;
            if seconds > 60 {
                return true;
            }
        }
        r.u(1);
        r.u(bits);
        r.u(1);
        r.flag()
    }

    fn poc_chunk(&mut self, data: &[u8], slot: u64, acts: &mut Vec<Act>) {
        acts.push(Act::Unit { from: 0, to: data.len() });
        let picture = match self.order {
            Order::HevcPoc => self.hevc_picture(data),
            _ => self.avc_picture(data),
        };
        let Some(Coded { epoch, poc, reorder, second }) = picture else {
            // no picture to order, it keeps its time and those that wait wait on
            self.unordered(slot);
            return;
        };
        if epoch != self.epoch {
            // ahead of the new slot, the times may start over there
            self.show_waiting(0);
            self.epoch = epoch;
        }
        let idx = self.decoded(slot, None, second);
        let at = self.waiting.partition_point(|waits| (waits.epoch, waits.poc) <= (epoch, poc));
        self.waiting.insert(at, Waiting { epoch, poc, idx, frame: self.frame });
        self.show_waiting(reorder);
    }

    /// Whether the unit's `field` is the second of the frame the picture before began.
    fn second_field(&mut self, field: Option<Field>) -> bool {
        let first = self.field.take();
        let second = first
            .zip(field)
            .is_some_and(|(first, own)| first.num == own.num && first.bottom != own.bottom);
        self.field = field.filter(|_| !second);
        second
    }

    /// The unit's picture, its parameter sets taken in.
    fn avc_picture(&mut self, data: &[u8]) -> Option<Coded> {
        let mut nals = std::mem::take(&mut self.nals);
        h264parse::split_nals_into(data, &mut nals);
        let mut picture = None;
        for n in &nals {
            match n.unit_type {
                h264parse::NAL_SPS | h264parse::NAL_PPS => self.param_set(n.raw(data)),
                h264parse::NAL_SLICE_NON_IDR | h264parse::NAL_SLICE_IDR if picture.is_none() => {
                    picture = Some(self.picture_order(n, data));
                }
                _ => {}
            }
        }
        self.nals = nals;
        picture.flatten()
    }

    /// [`avc_picture`](Self::avc_picture) of HEVC.
    fn hevc_picture(&mut self, data: &[u8]) -> Option<Coded> {
        let mut nals = std::mem::take(&mut self.hevc.nals);
        h265parse::split_nals_into(data, &mut nals);
        let mut picture = None;
        for nal in &nals {
            match nal.nal_type {
                h265parse::NAL_SPS | h265parse::NAL_PPS => self.hevc.param_set(nal, data),
                h265parse::NAL_EOS => self.hevc.fresh = true,
                slice if h265parse::is_slice_nal(slice) && picture.is_none() => {
                    picture = Some(self.hevc_order(nal, data));
                }
                _ => {}
            }
        }
        self.hevc.nals = nals;
        picture.flatten()
    }

    /// The picture of the slice segment `nal`, None when its sets are unknown. An IRAP picture with
    /// NoRaslOutputFlag starts an epoch (8.1.3, C.5.2.2). A field is a picture of its own here.
    fn hevc_order(&mut self, nal: &h265parse::Nal, data: &[u8]) -> Option<Coded> {
        let (raw, kind) = (nal.raw(data), nal.nal_type);
        let mut prefix = [0u8; 8];
        let len = de_emulate(raw.get(2..)?, &mut prefix);
        let mut r = BitReader::new(&prefix[..len]);
        r.flag();
        if h265parse::is_irap(kind) {
            r.flag();
        }
        let (pps_id, hevc) = (r.ue(), &mut self.hevc);
        let pps = hevc.pps.iter().find(|set| set.pps_id == pps_id)?;
        let sps = hevc.sps.iter().find(|set| set.sps_id == pps.sps_id)?;
        let sh = h265parse::parse_slice_header(raw, kind, sps, pps)?;
        let fresh = std::mem::take(&mut hevc.fresh);
        let starts = h265parse::is_irap(kind)
            && (fresh || h265parse::is_idr(kind) || h265parse::is_bla(kind));
        let poc = hevc.poc.compute(sps, &sh, kind, starts, nal.temporal_id);
        let reorder = sps.reorder_frames() as usize;
        Some(Coded { epoch: self.epoch + u32::from(starts), poc, reorder, second: false })
    }

    fn hevc_param_sets(&mut self, head: &[u8]) {
        let mut nals = std::mem::take(&mut self.hevc.nals);
        h265parse::split_nals_into(head, &mut nals);
        for nal in &nals {
            self.hevc.param_set(nal, head);
        }
        self.hevc.nals = nals;
    }

    /// The picture of the slice `n`, None when its sets are unknown. An IDR or a
    /// memory_management_control_operation 5 starts an epoch.
    fn picture_order(&mut self, n: &Nal, data: &[u8]) -> Option<Coded> {
        let raw = n.raw(data);
        let mut prefix = [0u8; 24];
        let len = de_emulate(raw.get(1..)?, &mut prefix);
        let mut r = BitReader::new(&prefix[..len]);
        r.ue();
        r.ue();
        let pps_id = r.ue();
        let pps = self.pps.iter().find(|p| p.pic_parameter_set_id == pps_id)?;
        let sps = self.sps.iter().find(|s| s.seq_parameter_set_id == pps.seq_parameter_set_id)?;
        let sh = h264parse::parse_slice_header(raw, n.unit_type, n.ref_idc, sps, pps)?;
        let idr = n.unit_type == h264parse::NAL_SLICE_IDR;
        let (top, bottom) = self.poc.compute(sps, &sh, idr, n.ref_idc);
        let epoch = self.epoch + u32::from(idr || std::mem::take(&mut self.mmco5));
        if sh.mmco_ops.iter().any(|m| m.op == 5) {
            self.mmco5 = true;
            self.poc.reset();
        }
        // Baseline has no B slices and order type 2 is that of decoding (8.2.1.3)
        let as_decoded = sps.profile_idc == 66 || sps.pic_order_cnt_type == 2;
        let reorder = if as_decoded { 0 } else { sps.num_reorder_frames() as usize };
        // the second field of an IDR frame is none itself (3.30, complementary reference pair)
        let field = Field { num: sh.frame_num, bottom: sh.bottom_field_flag };
        let second = self.second_field(sh.field_pic_flag.then_some(field)) && !idr;
        Some(Coded { epoch, poc: top.min(bottom), reorder, second })
    }

    fn param_sets(&mut self, head: &[u8]) {
        let mut nals = std::mem::take(&mut self.nals);
        h264parse::split_nals_into(head, &mut nals);
        for n in &nals {
            if matches!(n.unit_type, h264parse::NAL_SPS | h264parse::NAL_PPS) {
                self.param_set(n.raw(head));
            }
        }
        self.nals = nals;
    }

    /// An SPS or PPS takes the place of the one of its id.
    fn param_set(&mut self, nal: &[u8]) {
        match nal.first().map(|b| b & 0x1F) {
            Some(h264parse::NAL_SPS) => {
                if let Some(s) = h264parse::parse_sps(nal) {
                    self.sps.retain(|o| o.seq_parameter_set_id != s.seq_parameter_set_id);
                    self.sps.push(s);
                }
            }
            Some(h264parse::NAL_PPS) => {
                if let Some(p) = h264parse::parse_pps(nal) {
                    self.pps.retain(|o| o.pic_parameter_set_id != p.pic_parameter_set_id);
                    self.pps.push(p);
                }
            }
            _ => {}
        }
    }

    /// A unit out of the order of the pictures, stamped by its own `slot`.
    fn unordered(&mut self, slot: u64) {
        self.next += 1;
        self.stamps.push_back(Some(slot));
        self.last_in = Some(slot);
    }

    /// A unit at `slot` in decode order, shown at once or later by its kind, the `second` field of
    /// a frame with its first. Its index.
    fn decoded(&mut self, slot: u64, kind: Option<Vop>, second: bool) -> u64 {
        // ahead of the new slot, the times may start over there
        if !second && kind.is_some_and(|kind| kind != Vop::B) {
            self.show_waiting(0);
        }
        let idx = self.next;
        self.next += 1;
        if !second {
            self.frame = idx;
        }
        self.stamps.push_back(None);
        let at = self.slots.iter().rposition(|held| *held <= slot).map_or(0, |at| at + 1);
        self.slots.insert(at, slot);
        if let Some(gap) = self.last_in.and_then(|last| slot.checked_sub(last))
            && !self.stated
            && gap > 0
        {
            self.step = gap;
        }
        self.last_in = Some(slot);
        match kind {
            Some(Vop::B) => self.show(idx),
            Some(_) => self.waiting.push(Waiting { epoch: 0, poc: 0, idx, frame: self.frame }),
            None => {}
        }
        idx
    }

    /// The frames waiting past `keep`, lowest first, a field alone counts as its frame.
    fn show_waiting(&mut self, keep: usize) {
        let frames = self.waiting.chunk_by(|one, next| one.frame == next.frame).count();
        for _ in keep..frames {
            let first = self.waiting.first().map(|waits| waits.frame);
            while self.waiting.first().is_some_and(|waits| Some(waits.frame) == first) {
                let Waiting { idx, .. } = self.waiting.remove(0);
                self.show(idx);
            }
        }
    }

    /// The unit `idx` is the next shown, it takes the first slot left.
    fn show(&mut self, idx: u64) {
        let slot = match self.slots.pop_front() {
            Some(s) => s,
            None => self.last.map_or(0, |l| l.saturating_add(self.step)),
        };
        self.last = Some(slot);
        if let Some(s) = idx.checked_sub(self.base).and_then(|i| self.stamps.get_mut(i as usize)) {
            *s = Some(slot);
        }
    }
}

impl Hevc {
    /// An SPS or PPS takes the place of the one of its id.
    fn param_set(&mut self, nal: &h265parse::Nal, data: &[u8]) {
        match nal.nal_type {
            h265parse::NAL_SPS => {
                if let Some(sps) = h265parse::parse_sps(nal.raw(data)) {
                    self.sps.retain(|held| held.sps_id != sps.sps_id);
                    self.sps.push(sps);
                }
            }
            h265parse::NAL_PPS => {
                if let Some(pps) = h265parse::parse_pps(nal.raw(data)) {
                    self.pps.retain(|held| held.pps_id != pps.pps_id);
                    self.pps.push(pps);
                }
            }
            _ => {}
        }
    }
}

/// A unit of a [`Reorder`] on its way out.
pub struct Unit<'a> {
    pub bytes: &'a [u8],
    pub flags: BufferFlags,
    pub duration_ns: Option<u64>,
}

#[derive(Clone, Copy)]
struct Span {
    at: usize,
    len: usize,
    flags: BufferFlags,
    duration_ns: Option<u64>,
}

/// Bytes held at most before all units show at once, twice a second of 4K at 250 Mbit/s.
const MOST_BYTES: usize = 64 << 20;

/// A video stream's units on their way out, held in decode order until their presentation
/// stamps are known (`Retime`), a packed B-VOP stashed for the chunk after it. Held as copies
/// outside the pool, a pool buffer pinned while it waits would starve a small pool, the next
/// chunk could never be taken to free it.
pub struct Reorder {
    rt: Retime,
    /// The held units' bytes, `Span`s of it, compacted once its dead front outgrows the rest.
    arena: Vec<u8>,
    held: VecDeque<Span>,
    stash: Option<Span>,
    acts: Vec<Act>,
    /// The flags of a B-VOP unpacked.
    unpacked: BufferFlags,
}

impl Reorder {
    // Cold path, once per stream at preroll.
    #[allow(clippy::disallowed_methods)]
    pub fn new(rt: Retime, unpacked: BufferFlags) -> Self {
        Self {
            rt,
            arena: Vec::new(),
            held: VecDeque::with_capacity(MOST_HELD + 4),
            stash: None,
            acts: Vec::with_capacity(8),
            unpacked,
        }
    }

    /// [`Retime::take_sets`].
    pub fn take_sets(&mut self, sets: &[u8]) {
        self.rt.take_sets(sets);
    }

    pub fn reset(&mut self) {
        self.rt.reset();
        self.arena.clear();
        self.held.clear();
        self.stash = None;
    }

    /// Takes the chunk `data` at `slot` ns, a step behind the last without one, its key flag in
    /// `flags`. False when it holds no unit of its own.
    pub fn push(
        &mut self,
        data: &[u8],
        slot: Option<u64>,
        flags: BufferFlags,
        duration_ns: Option<u64>,
    ) -> bool {
        self.acts.clear();
        let slot = slot.unwrap_or_else(|| self.rt.follows());
        self.rt.chunk(data, slot, &mut self.acts);
        let Self { arena, held, stash, acts, unpacked, .. } = self;
        let mut keep = |from: usize, to: usize, flags: BufferFlags| {
            let at = arena.len();
            arena.extend_from_slice(data.get(from..to).unwrap_or_default());
            Span { at, len: arena.len() - at, flags, duration_ns }
        };
        let mut own = false;
        for act in acts.iter() {
            match *act {
                Act::Unit { from, to } => {
                    held.push_back(keep(from, to, flags));
                    own = true;
                }
                Act::Unstash => held.extend(stash.take()),
                Act::Stash { from, to } => *stash = Some(keep(from, to, *unpacked)),
                Act::Drop => *stash = None,
            }
        }
        if self.arena.len() > MOST_BYTES {
            self.rt.show_all();
        }
        own
    }

    /// The stream ended, every unit is stamped.
    pub fn finish(&mut self) {
        self.acts.clear();
        self.rt.finish(&mut self.acts);
        if self.acts.contains(&Act::Unstash) {
            self.held.extend(self.stash.take());
        }
    }

    /// The first unit is stamped now, whatever may still show before it.
    pub fn show_front(&mut self) {
        self.rt.show_front();
    }

    /// Whether a stamped unit waits to go out.
    pub fn backed_up(&self) -> bool {
        self.rt.peek().is_some()
    }

    /// The first unit in decode order with its stamp, None until that is known.
    pub fn front(&self) -> Option<(u64, Unit<'_>)> {
        let (pts, span) = (self.rt.peek()?, self.held.front()?);
        let bytes = self.arena.get(span.at..span.at + span.len).unwrap_or_default();
        Some((pts, Unit { bytes, flags: span.flags, duration_ns: span.duration_ns }))
    }

    /// The unit [`front`](Self::front) gave is out.
    pub fn pop(&mut self) {
        if self.rt.take().is_some() {
            self.held.pop_front();
            self.compact();
        }
    }

    fn compact(&mut self) {
        let live =
            self.held.front().map(|s| s.at).into_iter().chain(self.stash.map(|s| s.at)).min();
        let Some(live) = live else {
            self.arena.clear();
            return;
        };
        if live > 0 && live >= self.arena.len() / 2 {
            self.arena.copy_within(live.., 0);
            self.arena.truncate(self.arena.len() - live);
            self.held.iter_mut().chain(self.stash.as_mut()).for_each(|s| s.at -= live);
        }
    }
}

/// The picture_coding_type of the first picture of an MPEG-1 or MPEG-2 unit (ISO/IEC 13818-2
/// Table 6-12), a D picture shows as decoded, and the field it is by its picture_structure
/// (Table 6-14).
fn picture_kind(data: &[u8]) -> Option<(Vop, Option<Field>)> {
    let mut at = 0usize;
    let mut picture = None;
    while let Some(code) = start_code(data, at) {
        let body = data.get(code + 4..).unwrap_or_default();
        match (data.get(code + 3), picture) {
            (Some(0), None) => {
                let &[high, low, ..] = body else { return None };
                let kind = match low >> 3 & 7 {
                    1 => Vop::I,
                    2 => Vop::P,
                    _ => Vop::B,
                };
                picture = Some((kind, u32::from(high) << 2 | u32::from(low >> 6)));
            }
            // picture_coding_extension
            (Some(0xB5), Some((kind, num))) if body.first().is_some_and(|id| id >> 4 == 8) => {
                let structure = body.get(2).map_or(3, |octet| octet & 3);
                let field = matches!(structure, 1 | 2);
                return Some((kind, field.then_some(Field { num, bottom: structure == 2 })));
            }
            // the first slice, an MPEG-1 picture has no extension
            (Some(1..=0xAF), Some(_)) => break,
            _ => {}
        }
        at = code + 3;
    }
    picture.map(|(kind, _)| (kind, None))
}

/// The VOP start codes of `data`, up to `MOST_VOPS` of them and how many, and where a VOL
/// starts.
fn starts(data: &[u8]) -> ([usize; MOST_VOPS], usize, Option<usize>) {
    let (mut vops, mut n, mut vol) = ([0usize; MOST_VOPS], 0usize, None);
    let mut at = 0usize;
    while let Some(p) = start_code(data, at) {
        match data.get(p + 3) {
            Some(0xB6) if n < MOST_VOPS => {
                vops[n] = p;
                n += 1;
            }
            Some(0xB6) => n += 1,
            Some(0x20..=0x2F) if vol.is_none() => vol = Some(p),
            _ => {}
        }
        at = p + 3;
    }
    (vops, n, vol)
}

/// The bits of vop_time_increment the VOL at `at` sizes, from its vop_time_increment_resolution
/// (ISO/IEC 14496-2 6.2.3).
fn vol_time_bits(data: &[u8], at: usize) -> Option<u32> {
    let mut r = BitReader::new(data.get(at + 4..)?);
    r.u(1);
    r.u(8);
    let verid = if r.flag() {
        let v = r.u(4);
        r.u(3);
        v
    } else {
        1
    };
    if r.u(4) == 15 {
        r.u(16);
    }
    if r.flag() {
        r.u(3);
        if r.flag() {
            // the VBV parameters
            for n in [15, 1, 15, 1, 15, 1, 3, 11, 1, 15, 1] {
                r.u(n);
            }
        }
    }
    if r.u(2) == 3 && verid != 1 {
        r.u(4);
    }
    r.u(1);
    let resolution = r.u(16);
    match resolution {
        0 => None,
        1 => Some(1),
        n => Some(32 - (n - 1).leading_zeros()),
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests;
