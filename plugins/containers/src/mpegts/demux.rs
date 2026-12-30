//! Stacked state machines for sync, PSI section assembly and PES reassembly. Tables are sized
//! from [`Limits`] in [`Demux::new`], so a warmed up demuxer does not allocate.

use std::fmt;

use crate::mpegts::packet::{
    PACKET_LEN, PF_DISCONTINUITY, PF_PAYLOAD, PF_PCR, PF_PCR_INVALID, PF_RANDOM_ACCESS,
    PF_UNIT_START, PID_COUNT, PID_NULL, PID_PAT, Packet, PacketError, SYNC_BYTE, parse_packet,
    payload, pid_of,
};
use crate::mpegts::pes::{
    PES_HEADER_MAX, PH_BAD_TIMESTAMP, PH_DATA_ALIGNED, PH_PADDING, PH_SCRAMBLED, PesError,
    PesHeader, parse_pes_header,
};
use crate::mpegts::psi::{
    Encryption, PSI_SECTION_MAX, PsiError, SECTION_MAX, SF_DESCRIPTORS_TRUNCATED, SectionHeader,
    StreamInfo, TABLE_ID_PAT, TABLE_ID_PMT, carries_pes, check_section, next_es, pat_entry,
    pat_rows, pid_is_assignable, pmt_head, registration_of, section_total_len, stream_info,
};
use crate::mpegts::sync::{
    ANY_SIZE, EXTRA_HEADER_LEN, FRAMED_MAX, PacketSize, arrival_time_stamp, framed_len, only, scan,
    sync_offset,
};

/// Room for a whole PES header plus one packet payload, a split header is collected in the buffer.
pub const MIN_PES_BYTES: u32 = 512;
const _: () = assert!(MIN_PES_BYTES as usize >= PES_HEADER_MAX + PACKET_LEN);

/// TR 101 290 5.2.1 proposes five, cited from memory.
pub const SYNC_CONFIRM_DEFAULT: u8 = 5;
/// Bounds the search window to 16 * 204 + 4 = 3268 bytes. No spec basis.
pub const SYNC_CONFIRM_MAX: u8 = 16;
/// Sync positions after a loss that try only the lost size, and the most bytes one
/// [`AnomalyKind::SyncSkipped`] reports. No spec basis.
pub const RESYNC_BUDGET: u32 = 16 * 1024;
const _: () =
    assert!(RESYNC_BUDGET as usize > SYNC_CONFIRM_MAX as usize * FRAMED_MAX + EXTRA_HEADER_LEN);

/// Charged per PAT or PMT applied on top of its loops, for the walk of its event downstream.
pub const TABLE_WORK_BASE: u64 = 4096;
/// Table work each packet read repays, two per byte.
pub const TABLE_WORK_PER_PACKET: u64 = 2 * PACKET_LEN as u64;
/// Table work owed past which a new PAT or PMT is held, the latest per PID, until packets repay
/// it. Work charged stays under this, plus what the packets read repaid, plus one table.
pub const TABLE_WORK_ALLOWANCE: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// 1 to 1024, the rest raise [`AnomalyKind::ProgramLimit`] and are ignored.
    pub max_programs: u16,
    /// 1 to 256, the rest raise [`AnomalyKind::StreamLimit`] and are ignored.
    pub max_streams_per_program: u16,
    /// 1 to 8192, the rest raise [`AnomalyKind::PesPidLimit`] and are listed but not reassembled.
    pub max_pes_pids: u16,
    /// [`MIN_PES_BYTES`] to 2^30, a longer unit raises [`AnomalyKind::PesTooLarge`] and is
    /// dropped.
    pub max_pes_bytes: u32,
    /// Reserved when a PES PID is first mapped, at most `max_pes_bytes`.
    pub pes_reserve_bytes: u32,
    /// 64 to 4096, a longer section raises [`AnomalyKind::SectionTooLong`] and is skipped.
    pub max_section_bytes: u16,
    /// 1 to [`SYNC_CONFIRM_MAX`]. At 1 every sync byte passes for 188, so 192 and 204 never lock.
    pub sync_confirm: u8,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_programs: 64,
            max_streams_per_program: 32,
            max_pes_pids: 64,
            max_pes_bytes: 4 << 20,
            pes_reserve_bytes: 64 << 10,
            max_section_bytes: PSI_SECTION_MAX as u16,
            sync_confirm: SYNC_CONFIRM_DEFAULT,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub limits: Limits,
    /// Reassemble every clear PES stream unless deselected, else only [`Demux::select`]ed PIDs.
    pub select_all: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config { limits: Limits::default(), select_all: true }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigError {
    Programs,
    StreamsPerProgram,
    PesPids,
    PesBytes,
    PesReserve,
    SectionBytes,
    SyncConfirm,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ConfigError::Programs => "max_programs outside 1 to 1024",
            ConfigError::StreamsPerProgram => "max_streams_per_program outside 1 to 256",
            ConfigError::PesPids => "max_pes_pids outside 1 to 8192",
            ConfigError::PesBytes => "max_pes_bytes outside 512 to 2^30",
            ConfigError::PesReserve => "pes_reserve_bytes above max_pes_bytes",
            ConfigError::SectionBytes => "max_section_bytes outside 64 to 4096",
            ConfigError::SyncConfirm => "sync_confirm outside 1 to 16",
        })
    }
}

impl std::error::Error for ConfigError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum AnomalyKind {
    SyncLost,
    /// Detail is the byte count, at most [`RESYNC_BUDGET`] while the search goes on.
    SyncSkipped,
    /// Detail is the new size in bytes.
    PacketSizeChanged,
    TransportError,
    /// Detail is adaptation_field_length, zero for the reserved control value.
    AdaptationField,
    PcrInvalid,
    /// Payload ignored while it lasts. Detail is transport_scrambling_control.
    Scrambled,
    /// Detail is the expected value times 256 plus the value found.
    ContinuityLoss,
    Duplicate,
    PsiPointer,
    /// Detail is the size.
    SectionTooLong,
    /// Detail is the table_id.
    SectionCrc,
    /// Passed the CRC but is malformed, or names a PID it may not use.
    PsiMalformed,
    /// Detail is the section_number of a PAT section other than zero.
    PatSectionIgnored,
    /// Detail is the number ignored.
    ProgramLimit,
    /// Detail is the number ignored.
    StreamLimit,
    PesPidLimit,
    /// An elementary PID that is also a map PID, treated as PSI only.
    PidConflict,
    /// Listed, not reassembled unless selected by PID. Detail is the stream_type.
    EncryptedStream,
    DescriptorTruncated,
    PesStartCode,
    /// Malformed or cut off by the next unit.
    PesHeader,
    /// The unit carries no timestamp.
    PesTimestamp,
    /// The unit was dropped. Detail is the declared size, or the limit when unbounded.
    PesTooLarge,
    /// Detail is the number of bytes missing.
    PesTruncated,
    /// Buffer growth failed, the unit was dropped.
    PesAlloc,
}

impl AnomalyKind {
    /// A short tag for a log field.
    pub const fn name(self) -> &'static str {
        match self {
            AnomalyKind::SyncLost => "sync_lost",
            AnomalyKind::SyncSkipped => "sync_skipped",
            AnomalyKind::PacketSizeChanged => "packet_size_changed",
            AnomalyKind::TransportError => "transport_error",
            AnomalyKind::AdaptationField => "adaptation_field",
            AnomalyKind::PcrInvalid => "pcr_invalid",
            AnomalyKind::Scrambled => "scrambled",
            AnomalyKind::ContinuityLoss => "continuity_loss",
            AnomalyKind::Duplicate => "duplicate",
            AnomalyKind::PsiPointer => "psi_pointer",
            AnomalyKind::SectionTooLong => "section_too_long",
            AnomalyKind::SectionCrc => "section_crc",
            AnomalyKind::PsiMalformed => "psi_malformed",
            AnomalyKind::PatSectionIgnored => "pat_section_ignored",
            AnomalyKind::ProgramLimit => "program_limit",
            AnomalyKind::StreamLimit => "stream_limit",
            AnomalyKind::PesPidLimit => "pes_pid_limit",
            AnomalyKind::PidConflict => "pid_conflict",
            AnomalyKind::EncryptedStream => "encrypted_stream",
            AnomalyKind::DescriptorTruncated => "descriptor_truncated",
            AnomalyKind::PesStartCode => "pes_start_code",
            AnomalyKind::PesHeader => "pes_header",
            AnomalyKind::PesTimestamp => "pes_timestamp",
            AnomalyKind::PesTooLarge => "pes_too_large",
            AnomalyKind::PesTruncated => "pes_truncated",
            AnomalyKind::PesAlloc => "pes_alloc",
        }
    }
}

pub const ANOMALY_KINDS: usize = AnomalyKind::PesAlloc as usize + 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Anomaly {
    pub offset: u64,
    /// Meaning depends on the kind.
    pub detail: u32,
    pub pid: u16,
    pub kind: AnomalyKind,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub bytes: u64,
    pub packets: u64,
    /// TP_extra_header and parity bytes of the counted packets.
    pub framing_bytes: u64,
    pub null_packets: u64,
    pub scrambled_packets: u64,
    /// Packets of a PES PID outside any unit, such as before the first start.
    pub orphan_packets: u64,
    /// PAT and PMT sections that passed the CRC.
    pub sections: u64,
    /// Sections with another table_id or for an unknown program.
    pub other_sections: u64,
    pub pes_units: u64,
    pub pes_bytes: u64,
    /// Indexed by `AnomalyKind as usize`.
    pub anomalies: [u64; ANOMALY_KINDS],
}

pub fn anomaly_count(stats: &Stats, kind: AnomalyKind) -> u64 {
    stats.anomalies[kind as usize]
}

pub fn anomaly_total(stats: &Stats) -> u64 {
    stats.anomalies.iter().sum()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Program {
    /// Of a program level registration descriptor, zero when absent.
    pub registration: u32,
    pub number: u16,
    pub pmt_pid: u16,
    /// 0x1FFF when the program has no PCR or is not mapped yet.
    pub pcr_pid: u16,
    pub version: u8,
    pub mapped: bool,
    /// Programs mapped ahead of it, valid when `mapped`.
    pub nth: u32,
    stream_count: u16,
    block: u16,
    seen_crc: u32,
    seen_version: u8,
    seen: bool,
    keep: bool,
}

pub const UF_RANDOM_ACCESS: u8 = 0x01;
/// First unit after a continuity break, a discontinuity_indicator or a unit dropped whole.
pub const UF_DISCONTINUITY: u8 = 0x02;
pub const UF_DATA_ALIGNED: u8 = 0x04;
/// Packets were lost inside the unit, the payload is the part before the loss.
pub const UF_CORRUPT: u8 = 0x08;
pub const UF_TRUNCATED: u8 = 0x10;
pub const UF_SCRAMBLED: u8 = 0x20;
pub const UF_ENCRYPTED: u8 = 0x40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PesUnit<'a> {
    /// Borrowed from the input when it fit one transport packet, else from the PID's
    /// buffer.
    pub payload: &'a [u8],
    /// 90 kHz ticks.
    pub pts: Option<u64>,
    /// 90 kHz ticks, absent means equal to the PTS.
    pub dts: Option<u64>,
    /// Of the packet the unit started in, at its TP_extra_header for 192-byte packets.
    pub offset: u64,
    /// 30-bit arrival_time_stamp in 27 MHz ticks, 192-byte packets only.
    pub arrival: Option<u32>,
    pub pid: u16,
    pub stream_id: u8,
    /// `UF_*` bits.
    pub flags: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event<'a> {
    /// Programs that kept their number and map PID keep their map and get no new `Pmt` event.
    Pat {
        transport_stream_id: u16,
        version: u8,
        programs: &'a [Program],
    },
    Pmt {
        program: &'a Program,
        streams: &'a [StreamInfo],
    },
    /// PCR of a mapped program's PCR_PID, 27 MHz. `discontinuity` starts a new time base (2.4.3.5).
    Pcr {
        pid: u16,
        pcr: u64,
        discontinuity: bool,
        offset: u64,
        arrival: Option<u32>,
    },
    Pes(PesUnit<'a>),
    Anomaly(Anomaly),
}

const KIND_NONE: u8 = 0;
const KIND_PSI: u8 = 1;
const KIND_PES: u8 = 2;

const CC_UNSEEN: u8 = 0xFF;

const ATS_NONE: u32 = u32::MAX;

#[inline]
fn arrival_of(raw: u32) -> Option<u32> {
    (raw != ATS_NONE).then_some(raw)
}

const EF_PCR: u8 = 0x01;
/// The last packet was already a duplicate.
const EF_DUP: u8 = 0x02;
const EF_SCRAMBLED: u8 = 0x04;
const EF_ON: u8 = 0x08;
const EF_OFF: u8 = 0x10;
/// A payload came in the clear, on any PID and ahead of its map too.
const EF_CLEAR: u8 = 0x20;
/// The same of a scrambled one, [`EF_SCRAMBLED`] is of the last run of them alone.
const EF_HIDDEN: u8 = 0x40;

#[derive(Clone, Copy)]
struct PidEntry {
    finger: u32,
    slot: u16,
    kind: u8,
    cc: u8,
    flags: u8,
}

const PID_ENTRY_INIT: PidEntry =
    PidEntry { finger: 0, slot: 0, kind: KIND_NONE, cc: CC_UNSEEN, flags: 0 };

/// Digest of the last twelve bytes and the payload start. A duplicate is a byte copy except the
/// PCR at the front (2.4.3.3), so equal counters with different digests mean damage.
#[inline]
fn fingerprint(raw: &[u8; PACKET_LEN], payload_start: u8) -> u32 {
    let word = |i: usize| u32::from_le_bytes([raw[i], raw[i + 1], raw[i + 2], raw[i + 3]]);
    (word(176).wrapping_mul(0x9E37_79B1) ^ word(180)).wrapping_mul(0x85EB_CA6B)
        ^ word(184)
        ^ u32::from(payload_start)
}

/// Slot zero is the PAT.
#[derive(Clone, Copy)]
struct PsiSlot {
    pid: u16,
    /// Zero when no section is in progress.
    len: u16,
    /// Valid once three bytes are in.
    need: u16,
    used: bool,
    wanted: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PesState {
    Free,
    Idle,
    /// A header that did not fit the first packet.
    Header,
    Payload,
    Skip,
}

struct PesSlot {
    buf: Vec<u8>,
    pts: Option<u64>,
    dts: Option<u64>,
    offset: u64,
    arrival: u32,
    /// Valid when `bounded`.
    remaining: u32,
    pid: u16,
    state: PesState,
    stream_id: u8,
    flags: u8,
    /// `UF_*` bits waiting for the next unit start.
    pending: u8,
    /// `UF_*` bits every unit of the PID carries.
    always: u8,
    bounded: bool,
    wanted: bool,
}

const BLOCK_NONE: u16 = u16::MAX;

/// Where the machine goes on once what is due has gone out, first the PCR of the packet, then
/// anomalies, then the rest of a table. A unit is a step of its own, so it comes behind what was
/// raised ahead of it. One byte, what a step needs is in [`Hand`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Between packets.
    Packet,
    /// A packet is at hand and counted. Held tables come first, then its header.
    Head,
    /// The unit in progress is ready in the buffer, the payload starts another.
    Ended,
    /// The payload goes to the slot.
    Payload,
    /// A unit is ready in the buffer, completed by the packet.
    Full,
    /// A unit is ready that lies whole in the packet.
    Whole,
    /// More sections may follow in the packet.
    Sections,
    /// The input has ended, held tables come first.
    End,
    /// Units still in progress at the end, one slot after another.
    Flush,
    /// The unit of the slot is ready in the buffer.
    Flushed,
}

/// The rest of a table applied, run ahead of the [`Step`] that read it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Table {
    Idle,
    Pat,
    /// Units end on the PIDs the new map of a program left out, one slot after another.
    Follow {
        program: u16,
        slot: u16,
    },
    Pmt {
        program: u16,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    /// The front of the caller's input, taken off once the packet is read through.
    Input,
    Carry,
}

/// The packet at hand, or the end of the input.
#[derive(Clone, Copy)]
struct Hand {
    offset: u64,
    /// With `pid` and `jump` valid when `pcr_due`.
    pcr: u64,
    arrival: u32,
    pid: u16,
    /// Of `pes` or `psi_slots`, by the kind of the PID.
    slot: u16,
    /// Bytes into the packet, where the next section or the unit in it starts.
    from: u8,
    /// Of the unit in the packet.
    len: u8,
    /// The discontinuity_indicator.
    jump: bool,
    pcr_due: bool,
}

const HAND_INIT: Hand = Hand {
    offset: 0,
    pcr: 0,
    arrival: ATS_NONE,
    pid: PID_NULL,
    slot: 0,
    from: 0,
    len: 0,
    jump: false,
    pcr_due: false,
};

/// Anomalies in the order raised, sized for the most one table can raise.
struct Raised {
    rows: Vec<Anomaly>,
    out: usize,
}

impl Raised {
    #[inline]
    fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.out = 0;
    }

    #[inline(never)]
    fn take(&mut self) -> Option<Anomaly> {
        let next = self.rows.get(self.out).copied();
        self.out += 1;
        if self.out >= self.rows.len() {
            self.clear();
        }
        next
    }
}

/// An event as indices, turned into an [`Event`] once the machine stands still.
enum Ready<'d> {
    Anomaly(Anomaly),
    Pcr,
    Pat,
    Pmt { program: u16 },
    Unit { slot: u16, body: Body<'d> },
}

enum Body<'d> {
    Buffer,
    Carry { from: usize, len: usize },
    Input(&'d [u8]),
}

#[inline(never)]
fn note(
    stats: &mut Stats,
    raised: &mut Raised,
    kind: AnomalyKind,
    pid: u16,
    offset: u64,
    detail: u32,
) {
    stats.anomalies[kind as usize] += 1;
    debug_assert!(raised.rows.len() < raised.rows.capacity());
    if raised.rows.len() < raised.rows.capacity() {
        raised.rows.push(Anomaly { offset, detail, pid, kind });
    }
}

pub struct Demux {
    cfg: Config,
    /// See [`Demux::only`].
    only: Option<u16>,
    step: Step,
    table: Table,
    source: Source,
    /// No more input follows, see [`Demux::finish`].
    ending: bool,
    hand: Hand,
    raised: Raised,
    locked: bool,
    /// Of the current lock, or of the last one while hunting.
    size: PacketSize,
    sized: bool,
    carry_len: usize,
    carry: [u8; FRAMED_MAX],
    /// `sync_confirm` packets of the largest size after up to one TP_extra_header already passed.
    hunt: Vec<u8>,
    /// The first position not judged yet, or while locked the first packet not read yet.
    hunt_at: usize,
    resync_left: u32,
    pos: u64,
    /// Dropped since alignment was lost, not reported yet.
    skipped: u64,
    pids: Vec<PidEntry>,
    /// So a rebuild need not sweep the whole PID table.
    routed: Vec<u16>,
    map_dirty: bool,
    psi_slots: Vec<PsiSlot>,
    psi_buf: Vec<u8>,
    pat_seen: bool,
    pat_version: u8,
    pat_crc: u32,
    transport_stream_id: u16,
    network_pid: u16,
    /// First maps read, for [`Program::nth`].
    maps: u32,
    programs: Vec<Program>,
    programs_next: Vec<Program>,
    /// `max_streams_per_program` rows per program, indexed by `Program::block`. Reserved for all
    /// and written up to the last block given out, so a high limit costs address space alone.
    streams: Vec<StreamInfo>,
    /// A program's map before a new version, PID and stream type of each stream.
    was: Vec<(u16, u8)>,
    free_blocks: Vec<u16>,
    pes: Vec<PesSlot>,
    stats: Stats,
    /// Table work charged and not yet repaid, see [`TABLE_WORK_ALLOWANCE`].
    table_debt: u64,
    /// The latest current section per PSI slot held while in debt, its PID and length, zero
    /// when none.
    held: Vec<(u16, u16)>,
    held_buf: Vec<u8>,
    held_count: usize,
}

enum Grow {
    TooLarge,
    Alloc,
}

/// Never grows capacity past `max`.
#[inline]
fn push_bytes(buf: &mut Vec<u8>, data: &[u8], max: usize) -> Result<(), Grow> {
    let need = buf.len() + data.len();
    if need > max {
        return Err(Grow::TooLarge);
    }
    if need > buf.capacity() {
        let target = need.max(buf.capacity().saturating_mul(2)).min(max);
        if buf.try_reserve_exact(target - buf.len()).is_err() {
            return Err(Grow::Alloc);
        }
    }
    buf.extend_from_slice(data);
    Ok(())
}

fn apply_header(slot: &mut PesSlot, header: &PesHeader, stats: &mut Stats, raised: &mut Raised) {
    slot.stream_id = header.stream_id;
    slot.pts = header.pts;
    slot.dts = header.dts;
    slot.bounded = header.payload_len.is_some();
    slot.remaining = header.payload_len.unwrap_or(0);
    if header.flags & PH_DATA_ALIGNED != 0 {
        slot.flags |= UF_DATA_ALIGNED;
    }
    if header.flags & PH_SCRAMBLED != 0 {
        slot.flags |= UF_SCRAMBLED;
    }
    if header.flags & PH_BAD_TIMESTAMP != 0 {
        note(stats, raised, AnomalyKind::PesTimestamp, slot.pid, slot.offset, 0);
    }
}

fn pes_error_kind(e: PesError) -> AnomalyKind {
    match e {
        PesError::StartCode => AnomalyKind::PesStartCode,
        PesError::Syntax | PesError::Length => AnomalyKind::PesHeader,
    }
}

/// The unit in progress is lost whole and the rest of it is skipped.
fn pes_drop(
    slot: &mut PesSlot,
    kind: AnomalyKind,
    detail: usize,
    stats: &mut Stats,
    raised: &mut Raised,
) {
    note(stats, raised, kind, slot.pid, slot.offset, detail as u32);
    slot.state = PesState::Skip;
    slot.pending |= UF_DISCONTINUITY;
}

/// Adds to the unit in progress, false when it was dropped instead.
#[inline]
fn pes_append(
    slot: &mut PesSlot,
    data: &[u8],
    max: usize,
    stats: &mut Stats,
    raised: &mut Raised,
) -> bool {
    match push_bytes(&mut slot.buf, data, max) {
        Ok(()) => return true,
        Err(Grow::TooLarge) => pes_drop(slot, AnomalyKind::PesTooLarge, max, stats, raised),
        Err(Grow::Alloc) => pes_drop(slot, AnomalyKind::PesAlloc, 0, stats, raised),
    }
    false
}

/// The unit in progress ends early, true when it is to go out.
fn pes_end(slot: &mut PesSlot, stats: &mut Stats, raised: &mut Raised) -> bool {
    let was = slot.state;
    match was {
        PesState::Payload if slot.bounded => {
            note(stats, raised, AnomalyKind::PesTruncated, slot.pid, slot.offset, slot.remaining);
            slot.flags |= UF_TRUNCATED;
        }
        PesState::Payload => {}
        // The unit is lost whole, the one starting next may build on it.
        PesState::Header => {
            note(stats, raised, AnomalyKind::PesHeader, slot.pid, slot.offset, 0);
            slot.pending |= UF_DISCONTINUITY;
        }
        _ => return false,
    }
    slot.state = PesState::Idle;
    was == PesState::Payload
}

/// The header of a unit, in `data` from byte `hand.from` of the packet on, or in the buffer with
/// `data` behind it when it did not fit the packets before.
#[inline(never)]
fn pes_header(
    slot: &mut PesSlot,
    hand: &mut Hand,
    data: &[u8],
    max: usize,
    stats: &mut Stats,
    raised: &mut Raised,
) -> Step {
    let split = slot.state == PesState::Header;
    if split && !pes_append(slot, data, max, stats, raised) {
        return Step::Packet;
    }
    let bytes = if split { &slot.buf[..] } else { data };
    let header = match parse_pes_header(bytes) {
        Ok(Some(header)) => header,
        Ok(None) => {
            if !split && pes_append(slot, data, max, stats, raised) {
                slot.state = PesState::Header;
            }
            return Step::Packet;
        }
        Err(e) => {
            pes_drop(slot, pes_error_kind(e), 0, stats, raised);
            return Step::Packet;
        }
    };
    let head = usize::from(header.header_len).min(bytes.len());
    let have = bytes.len() - head;
    apply_header(slot, &header, stats, raised);
    if header.flags & PH_PADDING != 0 {
        slot.state = PesState::Skip;
        return Step::Packet;
    }
    if split {
        slot.buf.drain(..head);
    }
    if let Some(len) = header.payload_len {
        let len = len as usize;
        if have >= len {
            slot.state = PesState::Idle;
            if split {
                slot.buf.truncate(len);
                return Step::Full;
            }
            // Both lie inside one packet.
            (hand.from, hand.len) = (hand.from + head as u8, len as u8);
            return Step::Whole;
        }
        if len > max {
            pes_drop(slot, AnomalyKind::PesTooLarge, len, stats, raised);
            return Step::Packet;
        }
        slot.remaining = (len - have) as u32;
    }
    if split || pes_append(slot, &data[head..], max, stats, raised) {
        slot.state = PesState::Payload;
    }
    Step::Packet
}

#[inline]
fn pes_packet(
    slot: &mut PesSlot,
    hand: &mut Hand,
    pkt: &Packet,
    data: &[u8],
    max: usize,
    stats: &mut Stats,
    raised: &mut Raised,
) -> Step {
    if pkt.flags & PF_UNIT_START != 0 {
        // H.222.0 2.4.3.3, exactly one PES packet starts here, so the previous one ends.
        if pes_end(slot, stats, raised) {
            return Step::Ended;
        }
        slot.buf.clear();
        slot.flags = slot.pending;
        slot.pending = 0;
        slot.offset = hand.offset;
        slot.arrival = hand.arrival;
        hand.from = pkt.payload_start;
        return pes_header(slot, hand, data, max, stats, raised);
    }
    match slot.state {
        PesState::Payload => {
            let take =
                if slot.bounded { data.len().min(slot.remaining as usize) } else { data.len() };
            if pes_append(slot, &data[..take], max, stats, raised) && slot.bounded {
                slot.remaining -= take as u32;
                if slot.remaining == 0 {
                    slot.state = PesState::Idle;
                    return Step::Full;
                }
            }
            Step::Packet
        }
        PesState::Header => pes_header(slot, hand, data, max, stats, raised),
        _ => {
            stats.orphan_packets += 1;
            Step::Packet
        }
    }
}

/// Packets are missing, true when the part of the unit before them is to go out. Nothing is left
/// to do the second time.
fn pes_break(slot: &mut PesSlot) -> bool {
    let out = slot.state == PesState::Payload && !slot.buf.is_empty();
    if out {
        slot.flags |= UF_CORRUPT;
    }
    if matches!(slot.state, PesState::Payload | PesState::Header) {
        slot.state = PesState::Skip;
    }
    slot.pending |= UF_DISCONTINUITY;
    out
}

impl Demux {
    #[allow(clippy::disallowed_methods)] // one-time setup, the steady state never allocates
    pub fn new(cfg: Config) -> Result<Demux, ConfigError> {
        let l = cfg.limits;
        if !(1..=1024).contains(&l.max_programs) {
            return Err(ConfigError::Programs);
        }
        if !(1..=256).contains(&l.max_streams_per_program) {
            return Err(ConfigError::StreamsPerProgram);
        }
        if !(1..=PID_COUNT).contains(&usize::from(l.max_pes_pids)) {
            return Err(ConfigError::PesPids);
        }
        if !(MIN_PES_BYTES..=1 << 30).contains(&l.max_pes_bytes) {
            return Err(ConfigError::PesBytes);
        }
        if l.pes_reserve_bytes > l.max_pes_bytes {
            return Err(ConfigError::PesReserve);
        }
        if !(64..=SECTION_MAX).contains(&usize::from(l.max_section_bytes)) {
            return Err(ConfigError::SectionBytes);
        }
        if !(1..=SYNC_CONFIRM_MAX).contains(&l.sync_confirm) {
            return Err(ConfigError::SyncConfirm);
        }
        let programs = usize::from(l.max_programs);
        let streams = usize::from(l.max_streams_per_program);
        let psi_slots = programs + 1;
        // One per row of a section, at least four bytes, one per stream of every program in the
        // rebuild behind it, and a few of the packet itself or the table as a whole.
        let raised = usize::from(l.max_section_bytes) / 4 + programs * streams + 8;
        let mut pes = Vec::with_capacity(usize::from(l.max_pes_pids));
        for _ in 0..l.max_pes_pids {
            pes.push(PesSlot {
                buf: Vec::new(),
                pts: None,
                dts: None,
                offset: 0,
                arrival: ATS_NONE,
                remaining: 0,
                pid: PID_NULL,
                state: PesState::Free,
                stream_id: 0,
                flags: 0,
                pending: 0,
                always: 0,
                bounded: false,
                wanted: false,
            });
        }
        let mut d = Demux {
            cfg,
            only: None,
            step: Step::Packet,
            table: Table::Idle,
            source: Source::Input,
            ending: false,
            hand: HAND_INIT,
            raised: Raised { rows: Vec::with_capacity(raised), out: 0 },
            locked: false,
            size: PacketSize::Ts188,
            sized: false,
            carry_len: 0,
            carry: [0; FRAMED_MAX],
            hunt: Vec::with_capacity(usize::from(l.sync_confirm) * FRAMED_MAX + EXTRA_HEADER_LEN),
            hunt_at: 0,
            resync_left: 0,
            pos: 0,
            skipped: 0,
            pids: vec![PID_ENTRY_INIT; PID_COUNT],
            // The PAT, a map PID and a PCR PID per program, and the PES PIDs.
            routed: Vec::with_capacity(1 + 2 * programs + usize::from(l.max_pes_pids)),
            map_dirty: false,
            psi_slots: vec![
                PsiSlot { pid: PID_NULL, len: 0, need: 0, used: false, wanted: false };
                psi_slots
            ],
            psi_buf: vec![0; psi_slots * usize::from(l.max_section_bytes)],
            pat_seen: false,
            pat_version: 0,
            pat_crc: 0,
            transport_stream_id: 0,
            network_pid: PID_NULL,
            maps: 0,
            programs: Vec::with_capacity(programs),
            programs_next: Vec::with_capacity(programs),
            streams: Vec::with_capacity(programs * streams),
            was: Vec::with_capacity(streams),
            free_blocks: Vec::with_capacity(programs),
            pes,
            stats: Stats::default(),
            table_debt: 0,
            held: vec![(0, 0); psi_slots],
            held_buf: vec![0; psi_slots * usize::from(l.max_section_bytes)],
            held_count: 0,
        };
        d.reset();
        Ok(d)
    }

    /// Back to the state after [`Demux::new`], keeping all memory and [`Demux::only`]. Events not
    /// polled yet are dropped.
    pub fn reset(&mut self) {
        self.step = Step::Packet;
        self.table = Table::Idle;
        self.hand.pcr_due = false;
        self.ending = false;
        self.raised.clear();
        self.locked = false;
        self.size = PacketSize::Ts188;
        self.sized = false;
        self.carry_len = 0;
        self.hunt.clear();
        self.hunt_at = 0;
        self.resync_left = 0;
        self.skipped = 0;
        self.pos = 0;
        self.pids.fill(PID_ENTRY_INIT);
        self.routed.clear();
        for s in &mut self.psi_slots {
            s.used = false;
            s.len = 0;
        }
        self.pat_seen = false;
        self.transport_stream_id = 0;
        self.network_pid = PID_NULL;
        self.maps = 0;
        self.programs.clear();
        self.programs_next.clear();
        self.free_blocks.clear();
        for block in (0..self.cfg.limits.max_programs).rev() {
            self.free_blocks.push(block);
        }
        for s in &mut self.pes {
            s.state = PesState::Free;
            s.buf.clear();
            s.pending = 0;
        }
        self.stats = Stats::default();
        self.map_dirty = false;
        self.table_debt = 0;
        self.held.fill((0, 0));
        self.held_count = 0;
        if let (Some(e), Some(s)) =
            (self.pids.get_mut(usize::from(PID_PAT)), self.psi_slots.get_mut(0))
        {
            e.kind = KIND_PSI;
            e.slot = 0;
            s.used = true;
            s.pid = PID_PAT;
            self.routed.push(PID_PAT);
        }
    }

    /// The next bytes do not follow the previous ones. Partial state is dropped silently, the next
    /// unit per PID carries [`UF_DISCONTINUITY`], tables and offset are kept, every size is tried.
    /// Events not polled yet are dropped with the packet they are from and so is a
    /// [`Demux::finish`], a table among them stays applied.
    #[inline(never)]
    pub fn discontinuity(&mut self) {
        if let Table::Follow { program, .. } = self.table {
            self.follow(program);
            self.map_dirty = true;
        }
        self.step = Step::Packet;
        self.table = Table::Idle;
        self.hand.pcr_due = false;
        self.ending = false;
        self.raised.clear();
        self.locked = false;
        self.carry_len = 0;
        self.hunt.clear();
        self.hunt_at = 0;
        self.resync_left = 0;
        self.skipped = 0;
        for e in &mut self.pids {
            e.cc = CC_UNSEEN;
            e.flags &= !(EF_DUP | EF_SCRAMBLED);
        }
        for s in &mut self.psi_slots {
            s.len = 0;
        }
        for s in &mut self.pes {
            if s.state != PesState::Free {
                s.state = PesState::Idle;
                s.buf.clear();
                s.pending = UF_DISCONTINUITY;
            }
        }
    }

    /// Offset of the next packet read, one with events left keeps its own.
    pub fn set_position(&mut self, offset: u64) {
        self.pos = offset;
    }

    /// Offset of the first byte not yet consumed as a packet, one with events left counts as
    /// consumed.
    pub fn position(&self) -> u64 {
        self.pos
    }

    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// Of the current lock or the last one while searching, `None` before the first lock.
    pub fn packet_size(&self) -> Option<PacketSize> {
        self.sized.then_some(self.size)
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    pub fn programs(&self) -> &[Program] {
        &self.programs
    }

    pub fn streams(&self, program: &Program) -> &[StreamInfo] {
        let per = usize::from(self.cfg.limits.max_streams_per_program);
        let start = usize::from(program.block) * per;
        self.streams.get(start..start + usize::from(program.stream_count).min(per)).unwrap_or(&[])
    }

    pub fn transport_stream_id(&self) -> Option<u16> {
        self.pat_seen.then_some(self.transport_stream_id)
    }

    pub fn network_pid(&self) -> Option<u16> {
        (self.network_pid != PID_NULL).then_some(self.network_pid)
    }

    pub fn pes_buffer_capacity(&self) -> usize {
        self.pes.iter().map(|s| s.buf.capacity()).max().unwrap_or(0)
    }

    pub fn pes_pids(&self) -> usize {
        self.pes.iter().filter(|s| s.state != PesState::Free).count()
    }

    /// The raw presentation stamp of the unit of `pid` in progress, once its header is in.
    pub fn begun(&self, pid: u16) -> Option<u64> {
        let slot = self.pes.iter().find(|slot| slot.pid == pid)?;
        slot.pts.filter(|_| slot.state == PesState::Payload)
    }

    /// Whether all payload read on `pid` so far was scrambled, mapped or not, `None` before any.
    pub fn scrambled(&self, pid: u16) -> Option<bool> {
        let flags = self.pids.get(usize::from(pid))?.flags;
        (flags & (EF_CLEAR | EF_HIDDEN) != 0).then_some(flags & EF_CLEAR == 0)
    }

    /// Overrides [`Config::select_all`] from the next packet read, one with events left goes on
    /// as it was. The only way to get the units of an encrypted stream.
    pub fn select(&mut self, pid: u16, on: bool) {
        if let Some(e) = self.pids.get_mut(usize::from(pid)) {
            e.flags = (e.flags & !(EF_ON | EF_OFF)) | if on { EF_ON } else { EF_OFF };
            self.map_dirty = true;
        }
    }

    /// Called ahead of the first packet, the PAT rows of every program but `number` are passed over
    /// and count for no limit, so one program takes the memory of one however many are listed. A
    /// PAT that leaves it out later changes nothing.
    pub fn only(&mut self, number: u16) {
        self.only = Some(number);
    }

    /// The input ends with what [`Demux::poll`] is given until its next `None`. Units in progress
    /// and held tables follow it and leftover bytes are counted, then all is as after
    /// [`Demux::discontinuity`].
    pub fn finish(&mut self) {
        self.ending = true;
    }

    /// Reads `head` for the first map of the program [`Demux::only`] names and keeps it for a read
    /// from the start of `head`. Nothing counts as read or missed, the position is the map's end.
    /// False where the map does not hold from the start on, there is none or the first PAT leaves
    /// the program out, its PIDs may be another's there.
    pub fn learn(&mut self, mut head: &[u8]) -> bool {
        let (stats, debt) = (self.stats, self.table_debt);
        let (mut listed, mut mapped) = (None, false);
        self.finish();
        while !mapped && let Some(event) = self.poll(&mut head) {
            match event {
                Event::Pat { programs, .. } => _ = listed.get_or_insert(!programs.is_empty()),
                Event::Pmt { .. } => mapped = true,
                _ => {}
            }
        }
        self.discontinuity();
        self.pes.iter_mut().for_each(|slot| slot.pending = 0);
        self.held.fill((0, 0));
        self.held_count = 0;
        (self.stats, self.table_debt) = (stats, debt);
        mapped && listed == Some(true)
    }

    /// The next event in stream order, `None` once `input` is used up. Chunk boundaries never
    /// change the events. A packet with events left stays at the front of `input`, so what is
    /// left of it goes into the next call until there is none.
    #[inline]
    pub fn poll<'e, 'd: 'e>(&'e mut self, input: &mut &'d [u8]) -> Option<Event<'e>> {
        let before = input.len();
        let ready = self.advance(input);
        self.stats.bytes += (before - input.len()) as u64;
        Some(match ready? {
            Ready::Anomaly(anomaly) => Event::Anomaly(anomaly),
            Ready::Pcr => Event::Pcr {
                pid: self.hand.pid,
                pcr: self.hand.pcr,
                discontinuity: self.hand.jump,
                offset: self.hand.offset,
                arrival: arrival_of(self.hand.arrival),
            },
            Ready::Pat => Event::Pat {
                transport_stream_id: self.transport_stream_id,
                version: self.pat_version,
                programs: &self.programs,
            },
            Ready::Pmt { program } => {
                let program = self.programs.get(usize::from(program))?;
                Event::Pmt { program, streams: self.streams(program) }
            }
            Ready::Unit { slot, body } => {
                let held = self.pes.get(usize::from(slot))?;
                let payload = match body {
                    Body::Buffer => &held.buf,
                    Body::Carry { from, len } => self.carry.get(from..from + len).unwrap_or(&[]),
                    Body::Input(payload) => payload,
                };
                self.stats.pes_units += 1;
                self.stats.pes_bytes += payload.len() as u64;
                Event::Pes(PesUnit {
                    payload,
                    pts: held.pts,
                    dts: held.dts,
                    offset: held.offset,
                    arrival: arrival_of(held.arrival),
                    pid: held.pid,
                    stream_id: held.stream_id,
                    flags: held.flags | held.always,
                })
            }
        })
    }

    /// Runs until an event is ready or the input is used up.
    #[inline(never)]
    fn advance<'d>(&mut self, input: &mut &'d [u8]) -> Option<Ready<'d>> {
        loop {
            if self.hand.pcr_due {
                self.hand.pcr_due = false;
                return Some(Ready::Pcr);
            }
            if !self.raised.is_empty()
                && let Some(anomaly) = self.raised.take()
            {
                return Some(Ready::Anomaly(anomaly));
            }
            if self.table != Table::Idle {
                match self.table_step() {
                    Some(ready) => return Some(ready),
                    None => continue,
                }
            }
            let has_more = self.locked
                && self
                    .hunt
                    .len()
                    .saturating_sub(self.hunt_at)
                    .saturating_add(self.carry_len)
                    .saturating_add(input.len())
                    >= framed_len(self.size);
            match self.step {
                Step::Packet if self.map_dirty && (has_more || self.ending) => {
                    self.reselect(has_more);
                }
                Step::Packet => {
                    if self.read(input) || !self.raised.is_empty() {
                        continue;
                    }
                    if !self.ending {
                        return None;
                    }
                    self.ending = false;
                    self.hand.offset = self.pos;
                    self.step = Step::End;
                }
                Step::Whole => {
                    let body = self.whole(input);
                    self.packet_read(input);
                    return Some(Ready::Unit { slot: self.hand.slot, body });
                }
                Step::Full => {
                    self.packet_read(input);
                    return Some(Ready::Unit { slot: self.hand.slot, body: Body::Buffer });
                }
                Step::Ended => {
                    self.step = Step::Payload;
                    return Some(Ready::Unit { slot: self.hand.slot, body: Body::Buffer });
                }
                Step::Head | Step::Payload | Step::Sections => self.resume(input),
                // The last tables read hold at the end, whatever is owed.
                Step::End if self.held_count > 0 => self.release_held(),
                Step::End => self.count_leftover(),
                Step::Flush => {
                    if !self.flush_slot() {
                        self.discontinuity();
                        if input.is_empty() {
                            return None;
                        }
                    }
                }
                Step::Flushed => {
                    let slot = self.hand.slot;
                    (self.hand.slot, self.step) = (slot + 1, Step::Flush);
                    return Some(Ready::Unit { slot, body: Body::Buffer });
                }
            }
        }
    }

    /// Applies [`Demux::select`], for nothing when only the end follows.
    #[inline(never)]
    fn reselect(&mut self, charge: bool) {
        self.rebuild(self.pos);
        if charge {
            self.table_debt += self.table_cost(0);
        }
    }

    /// The packet at hand has nothing left, the next one follows.
    fn packet_read(&mut self, input: &mut &[u8]) {
        self.step = Step::Packet;
        if self.source == Source::Input {
            *input = input.get(framed_len(self.size)..).unwrap_or(&[]);
        }
    }

    /// The unit that lies in the packet at hand.
    fn whole<'d>(&self, input: &&'d [u8]) -> Body<'d> {
        let from = sync_offset(self.size) + usize::from(self.hand.from);
        let len = usize::from(self.hand.len);
        match self.source {
            Source::Input => Body::Input(input.get(from..from + len).unwrap_or(&[])),
            Source::Carry => Body::Carry { from, len },
        }
    }

    /// Goes on in the packet at hand, given up when `input` was changed for less than it.
    fn resume(&mut self, input: &mut &[u8]) {
        let carry;
        let unit = match self.source {
            Source::Input => *input,
            Source::Carry => {
                carry = self.carry;
                &carry[..]
            }
        };
        let raw =
            unit.get(sync_offset(self.size)..).and_then(|bytes| bytes.first_chunk::<PACKET_LEN>());
        let step = match (raw, self.step) {
            (Some(raw), Step::Sections) => self.sections(raw),
            (Some(raw), from) => self.packet(raw, from),
            (None, _) => Step::Packet,
        };
        match step {
            Step::Packet => self.packet_read(input),
            step => self.step = step,
        }
    }

    /// Reads packets until one has something to tell, false when the input is used up.
    fn read(&mut self, input: &mut &[u8]) -> bool {
        if !self.locked {
            return self.hunt(input);
        }
        let size = self.size;
        let len = framed_len(size);
        if !self.hunt.is_empty() {
            self.read_window(len);
            return true;
        }
        if self.carry_len > 0 {
            return self.read_carry(input, len);
        }
        // Told the size, the loop of the common one needs no arithmetic.
        match size {
            PacketSize::Ts188 => self.run(input, PacketSize::Ts188),
            _ => self.run(input, size),
        }
    }

    /// The packets that lie whole in `input`, what is left goes to the carry.
    #[inline(always)]
    fn run(&mut self, input: &mut &[u8], size: PacketSize) -> bool {
        let len = framed_len(size);
        self.source = Source::Input;
        let mut data = *input;
        while let Some((unit, rest)) = data.split_at_checked(len) {
            let Some(step) = self.unit(unit, size) else {
                *input = data;
                self.lose_sync();
                return true;
            };
            if step != Step::Packet {
                *input = data;
                self.step = step;
                return true;
            }
            data = rest;
            if self.hand.pcr_due || !self.raised.is_empty() {
                *input = data;
                return true;
            }
        }
        if let Some(carry) = self.carry.get_mut(..data.len()) {
            carry.copy_from_slice(data);
            self.carry_len = data.len();
        }
        *input = &[];
        false
    }

    /// Completes a packet cut by the end of the last input, false when this one is too short.
    #[inline(never)]
    fn read_carry(&mut self, input: &mut &[u8], len: usize) -> bool {
        let have = self.carry_len.min(len);
        let (head, rest) = input.split_at(input.len().min(len - have));
        if let Some(room) = self.carry.get_mut(have..have + head.len()) {
            room.copy_from_slice(head);
        }
        *input = rest;
        self.carry_len = have + head.len();
        if self.carry_len < len {
            return false;
        }
        self.carry_len = 0;
        if !self.carried(len) {
            self.lose_sync();
            self.hunt.extend_from_slice(self.carry.get(..len).unwrap_or(&[]));
        }
        true
    }

    /// Reads the next packet of the window the lock was found in, by way of the carry.
    #[inline(never)]
    fn read_window(&mut self, len: usize) {
        let rest = self.hunt.get(self.hunt_at..).unwrap_or(&[]);
        let have = rest.len().min(len);
        if let (Some(carry), Some(rest)) = (self.carry.get_mut(..have), rest.get(..have)) {
            carry.copy_from_slice(rest);
        }
        if have < len {
            self.carry_len = have;
            self.hunt.clear();
            self.hunt_at = 0;
        } else if self.carried(len) {
            self.hunt_at += len;
        } else {
            self.hunt.drain(..self.hunt_at);
            self.lose_sync();
        }
    }

    /// Reads the packet in the carry, false when it lacks the sync byte.
    fn carried(&mut self, len: usize) -> bool {
        self.source = Source::Carry;
        let carry = self.carry;
        let step = self.unit(carry.get(..len).unwrap_or(&[]), self.size);
        self.step = step.unwrap_or(Step::Packet);
        step.is_some()
    }

    /// Where the packet goes on, `None`, consuming nothing, when it lacks the sync byte.
    #[inline]
    fn unit(&mut self, unit: &[u8], size: PacketSize) -> Option<Step> {
        let raw = unit.get(sync_offset(size)..).and_then(|bytes| bytes.first_chunk::<PACKET_LEN>());
        let raw = raw.filter(|raw| raw[0] == SYNC_BYTE)?;
        if size == PacketSize::M2ts192 {
            self.hand.arrival =
                unit.first_chunk::<EXTRA_HEADER_LEN>().map_or(ATS_NONE, arrival_time_stamp);
        }
        self.hand.offset = self.pos;
        self.pos += unit.len() as u64;
        self.stats.framing_bytes += (unit.len() - PACKET_LEN) as u64;
        self.stats.packets += 1;
        self.table_debt = self.table_debt.saturating_sub(TABLE_WORK_PER_PACKET);
        Some(self.packet(raw, Step::Head))
    }

    /// Ends the packets, the units follow.
    #[inline(never)]
    fn count_leftover(&mut self) {
        (self.hand.slot, self.step) = (0, Step::Flush);
        let leftover = if self.locked { self.carry_len } else { self.hunt.len() } as u64;
        let dropped = self.skipped + leftover;
        if dropped > 0 {
            let detail = dropped.min(u64::from(u32::MAX)) as u32;
            self.note_sync(AnomalyKind::SyncSkipped, self.pos, detail);
        }
        self.pos += leftover;
    }

    /// Ends the unit of the slot, false past the last slot.
    #[inline(never)]
    fn flush_slot(&mut self) -> bool {
        let Some(held) = self.pes.get_mut(usize::from(self.hand.slot)) else { return false };
        match pes_end(held, &mut self.stats, &mut self.raised) {
            true => self.step = Step::Flushed,
            false => self.hand.slot += 1,
        }
        true
    }

    fn note_sync(&mut self, kind: AnomalyKind, offset: u64, detail: u32) {
        note(&mut self.stats, &mut self.raised, kind, PID_NULL, offset, detail);
    }

    #[inline(never)]
    fn lose_sync(&mut self) {
        self.note_sync(AnomalyKind::SyncLost, self.pos, 0);
        self.locked = false;
        self.skipped = 0;
        self.hunt_at = 0;
        self.resync_left = RESYNC_BUDGET;
    }

    /// A search that finds nothing still reports once per [`RESYNC_BUDGET`] bytes.
    fn skip(&mut self, n: usize) {
        self.pos += n as u64;
        self.skipped += n as u64;
        // `n` is at most one search window, which is smaller than the budget.
        if self.skipped >= u64::from(RESYNC_BUDGET) {
            self.skipped -= u64::from(RESYNC_BUDGET);
            self.note_sync(AnomalyKind::SyncSkipped, self.pos - self.skipped, RESYNC_BUDGET);
        }
    }

    /// Judges one window, false when that takes more input. After a loss only the lost size is
    /// tried for [`RESYNC_BUDGET`] positions so damage cannot flip it, then every size, which
    /// picks up a real size change.
    #[inline(never)]
    fn hunt(&mut self, input: &mut &[u8]) -> bool {
        let confirm = usize::from(self.cfg.limits.sync_confirm);
        let room = self.hunt.capacity().saturating_sub(self.hunt.len());
        let (head, rest) = input.split_at(room.min(input.len()));
        self.hunt.extend_from_slice(head);
        *input = rest;
        let resync = self.resync_left > 0;
        let (allowed, limit) = if resync {
            (only(self.size), self.resync_left as usize)
        } else {
            (ANY_SIZE, usize::MAX)
        };
        let found = scan(&self.hunt, self.hunt_at, confirm, allowed, limit);
        let judged = found.at.saturating_sub(self.hunt_at);
        self.resync_left = self.resync_left.saturating_sub(judged as u32);
        if let Some(size) = found.size {
            self.lock(size, found.at.saturating_sub(sync_offset(size)));
            return true;
        }
        // The last bytes passed over stay, they may be the header of a 192-byte packet.
        let drop = found.at.saturating_sub(EXTRA_HEADER_LEN);
        self.hunt.drain(..drop);
        self.hunt_at = found.at - drop;
        self.skip(drop);
        // Judge again when the candidate set widened, or when new input fits.
        let widened = resync && self.resync_left == 0;
        if !widened && judged == 0 {
            *input = &[];
        }
        widened || !input.is_empty()
    }

    /// The packets are read from `start` of the window on.
    fn lock(&mut self, size: PacketSize, start: usize) {
        self.skip(start);
        if self.skipped > 0 {
            let detail = self.skipped.min(u64::from(u32::MAX)) as u32;
            self.note_sync(AnomalyKind::SyncSkipped, self.pos, detail);
            self.skipped = 0;
        }
        if self.sized && size != self.size {
            let detail = framed_len(size) as u32;
            self.note_sync(AnomalyKind::PacketSizeChanged, self.pos, detail);
        }
        self.size = size;
        self.sized = true;
        self.locked = true;
        self.resync_left = 0;
        self.hand.arrival = ATS_NONE;
        self.hunt_at = start;
    }

    /// Reads the packet at hand from `Head` or `Payload` on, its header each time as that
    /// costs less than to keep it.
    fn packet(&mut self, raw: &[u8; PACKET_LEN], from: Step) -> Step {
        if from == Step::Head && self.held_count > 0 && self.table_debt <= TABLE_WORK_ALLOWANCE {
            self.release_held();
            return Step::Head;
        }
        let pkt = match parse_packet(raw) {
            Ok(pkt) => pkt,
            Err(e) => {
                self.refuse(raw, e);
                return Step::Packet;
            }
        };
        // Only a unit in progress is ever ended ahead of the payload.
        let mut broke = false;
        let mut kind = KIND_PES;
        if from != Step::Payload {
            match self.look(raw, &pkt) {
                Ok(looked) => (kind, broke) = looked,
                Err(step) => return step,
            }
        }
        let slot = usize::from(self.hand.slot);
        let lost = broke || pkt.scrambling != 0;
        if kind == KIND_PES {
            let Some(s) = self.pes.get_mut(slot) else { return Step::Packet };
            // A legal splice on a new PES start ends a prior unbounded unit cleanly.
            let clean_splice = s.state == PesState::Payload
                && !s.bounded
                && pkt.scrambling == 0
                && pkt.flags & (PF_DISCONTINUITY | PF_UNIT_START)
                    == (PF_DISCONTINUITY | PF_UNIT_START);
            if lost && !clean_splice && pes_break(s) {
                return Step::Ended;
            }
            if pkt.scrambling != 0 {
                return Step::Packet;
            }
            let max = self.cfg.limits.max_pes_bytes as usize;
            let (stats, raised) = (&mut self.stats, &mut self.raised);
            return pes_packet(s, &mut self.hand, &pkt, payload(raw, &pkt), max, stats, raised);
        }
        if lost && let Some(s) = self.psi_slots.get_mut(slot) {
            s.len = 0;
        }
        match pkt.scrambling {
            0 => self.psi_packet(raw, &pkt),
            _ => Step::Packet,
        }
    }

    /// The kind of the PID, its slot in [`Hand`] and whether packets of it are missing, or where
    /// to go when there is no payload to deliver. Inlined, a [`Packet`] passed on through memory
    /// costs more than reading it.
    #[inline(always)]
    fn look(&mut self, raw: &[u8; PACKET_LEN], pkt: &Packet) -> Result<(u8, bool), Step> {
        let offset = self.hand.offset;
        // H.222.0 2.4.3.3, null packets have no defined continuity or payload.
        if pkt.pid == PID_NULL {
            self.stats.null_packets += 1;
            return Err(Step::Packet);
        }
        let index = usize::from(pkt.pid);
        let Some(entry) = self.pids.get_mut(index) else { return Err(Step::Packet) };
        if pkt.flags & (PF_PCR | PF_PCR_INVALID) != 0 {
            if pkt.flags & PF_PCR_INVALID != 0 {
                let kind = AnomalyKind::PcrInvalid;
                note(&mut self.stats, &mut self.raised, kind, pkt.pid, offset, 0);
            } else if entry.flags & EF_PCR != 0 {
                (self.hand.pcr, self.hand.pid) = (pkt.pcr, pkt.pid);
                self.hand.jump = pkt.flags & PF_DISCONTINUITY != 0;
                self.hand.pcr_due = true;
            }
        }
        // Both describe the next PES packet on the PID (2.4.3.5), even on a packet without payload.
        if entry.kind == KIND_PES
            && pkt.flags & (PF_DISCONTINUITY | PF_RANDOM_ACCESS) != 0
            && let Some(held) = self.pes.get_mut(usize::from(entry.slot))
        {
            if pkt.flags & PF_RANDOM_ACCESS != 0 {
                held.pending |= UF_RANDOM_ACCESS;
            }
            if pkt.flags & PF_DISCONTINUITY != 0 {
                held.pending |= UF_DISCONTINUITY;
            }
        }
        // The counter does not advance without payload (2.4.3.3), nothing left to do.
        if pkt.flags & PF_PAYLOAD == 0 {
            return Err(Step::Packet);
        }

        let finger = fingerprint(raw, pkt.payload_start);
        let mut broke = false;
        if entry.cc != CC_UNSEEN {
            let expected = (entry.cc + 1) & 0x0F;
            if pkt.continuity == expected {
                entry.flags &= !EF_DUP;
            } else if pkt.continuity == entry.cc
                && entry.flags & EF_DUP == 0
                && finger == entry.finger
            {
                // Sent at most twice (2.4.3.3), the copy carries nothing new.
                entry.flags |= EF_DUP;
                let kind = AnomalyKind::Duplicate;
                note(&mut self.stats, &mut self.raised, kind, pkt.pid, offset, 0);
                return Err(Step::Packet);
            } else {
                entry.flags &= !EF_DUP;
                broke = true;
                // A jump announced by discontinuity_indicator is legal, not a loss.
                if pkt.flags & PF_DISCONTINUITY == 0 {
                    let detail = (u32::from(expected) << 8) | u32::from(pkt.continuity);
                    let kind = AnomalyKind::ContinuityLoss;
                    note(&mut self.stats, &mut self.raised, kind, pkt.pid, offset, detail);
                }
            }
        }
        entry.cc = pkt.continuity;
        entry.finger = finger;
        if pkt.scrambling != 0 {
            self.stats.scrambled_packets += 1;
            if entry.flags & EF_SCRAMBLED == 0 {
                entry.flags |= EF_SCRAMBLED | EF_HIDDEN;
                let (kind, detail) = (AnomalyKind::Scrambled, u32::from(pkt.scrambling));
                note(&mut self.stats, &mut self.raised, kind, pkt.pid, offset, detail);
            }
        } else {
            entry.flags = (entry.flags & !EF_SCRAMBLED) | EF_CLEAR;
        }
        if entry.kind == KIND_NONE {
            return Err(Step::Packet);
        }
        self.hand.slot = entry.slot;
        Ok((entry.kind, broke))
    }

    #[inline(never)]
    fn refuse(&mut self, raw: &[u8; PACKET_LEN], why: PacketError) {
        let (kind, detail) = match why {
            PacketError::Sync => (AnomalyKind::SyncLost, 0),
            PacketError::TransportError => (AnomalyKind::TransportError, 0),
            PacketError::ReservedControl => (AnomalyKind::AdaptationField, 0),
            PacketError::AdaptationLength => (AnomalyKind::AdaptationField, u32::from(raw[4])),
        };
        note(&mut self.stats, &mut self.raised, kind, pid_of(raw), self.hand.offset, detail);
    }

    #[inline(never)]
    fn psi_packet(&mut self, raw: &[u8; PACKET_LEN], pkt: &Packet) -> Step {
        let slot = usize::from(self.hand.slot);
        let Some(&PsiSlot { pid, len, .. }) = self.psi_slots.get(slot) else {
            return Step::Packet;
        };
        let data = payload(raw, pkt);
        if pkt.flags & PF_UNIT_START == 0 {
            if len > 0 {
                self.section_bytes(slot, data);
            }
            self.hand.from = PACKET_LEN as u8;
            return self.sections(raw);
        }
        // 2.4.4.2, pointer_field counts the bytes before the first section start.
        let (kind, offset) = (AnomalyKind::PsiPointer, self.hand.offset);
        let Some((&pointer, rest)) = data.split_first() else {
            note(&mut self.stats, &mut self.raised, kind, pid, offset, 0);
            return Step::Packet;
        };
        let tail = rest.get(..usize::from(pointer));
        if let Some(tail) = tail.filter(|_| len > 0) {
            self.section_bytes(slot, tail);
        }
        self.psi_slots[slot].len = 0;
        if tail.is_none() {
            note(&mut self.stats, &mut self.raised, kind, pid, offset, u32::from(pointer));
            return Step::Packet;
        }
        self.hand.from = pkt.payload_start + 1 + pointer;
        self.sections(raw)
    }

    /// Sections follow back to back until stuffing (2.4.4) or the packet end, read until one
    /// raises something or changes a table.
    fn sections(&mut self, raw: &[u8; PACKET_LEN]) -> Step {
        loop {
            if self.table != Table::Idle || !self.raised.is_empty() {
                return Step::Sections;
            }
            let data = raw.get(usize::from(self.hand.from)..).unwrap_or(&[]);
            if data.first().is_none_or(|&table_id| table_id == 0xFF) {
                return Step::Packet;
            }
            match self.section_bytes(usize::from(self.hand.slot), data) {
                Some(used) if used > 0 => self.hand.from += used as u8,
                _ => return Step::Packet,
            }
        }
    }

    /// Returns the bytes consumed, `None` to skip the rest of the packet.
    fn section_bytes(&mut self, slot: usize, data: &[u8]) -> Option<usize> {
        let max = usize::from(self.cfg.limits.max_section_bytes);
        let area = self.psi_buf.get_mut(slot * max..(slot + 1) * max)?;
        let s = self.psi_slots.get_mut(slot)?;
        let mut len = usize::from(s.len);
        let mut need = usize::from(s.need);
        let mut used = 0;
        if len < 3 {
            let n = (3 - len).min(data.len());
            area.get_mut(len..len + n)?.copy_from_slice(&data[..n]);
            len += n;
            used = n;
            if len < 3 {
                s.len = len as u16;
                return Some(used);
            }
            need = section_total_len(area[1], area[2]);
            if need > area.len() {
                s.len = 0;
                let (kind, detail) = (AnomalyKind::SectionTooLong, need as u32);
                note(&mut self.stats, &mut self.raised, kind, s.pid, self.hand.offset, detail);
                return None;
            }
            s.need = need as u16;
        }
        let n = need.saturating_sub(len).min(data.len() - used);
        area.get_mut(len..len + n)?.copy_from_slice(&data[used..used + n]);
        len += n;
        used += n;
        if len < need {
            s.len = len as u16;
            return Some(used);
        }
        s.len = 0;
        let pid = s.pid;
        // The section bytes live outside `self` while tables are updated from them.
        let buf = std::mem::take(&mut self.psi_buf);
        self.section(slot, pid, buf.get(slot * max..slot * max + need).unwrap_or(&[]));
        self.psi_buf = buf;
        Some(used)
    }

    fn section(&mut self, slot: usize, pid: u16, sec: &[u8]) {
        // Only table_id 0 on PID 0, a map PID may also carry private sections (2.4.4, 2.4.4.10).
        let expect = if slot == 0 { TABLE_ID_PAT } else { TABLE_ID_PMT };
        if sec.first() != Some(&expect) {
            self.stats.other_sections += 1;
            return;
        }
        let h = match check_section(sec) {
            Ok(h) => h,
            Err(e) => {
                let (kind, detail) = match e {
                    PsiError::Crc => (AnomalyKind::SectionCrc, u32::from(expect)),
                    _ => (AnomalyKind::PsiMalformed, 0),
                };
                note(&mut self.stats, &mut self.raised, kind, pid, self.hand.offset, detail);
                return;
            }
        };
        self.stats.sections += 1;
        // 2.4.4.5 and 2.4.4.9, a table with current_next_indicator 0 is not yet applicable.
        if !h.current {
            return;
        }
        if self.table_debt > TABLE_WORK_ALLOWANCE {
            self.hold(slot, pid, sec);
            return;
        }
        self.apply_table(slot, pid, sec, &h);
    }

    /// Updates the programs and streams and charges the table, [`Table`] says what follows.
    fn apply_table(&mut self, slot: usize, pid: u16, sec: &[u8], h: &SectionHeader) {
        let offset = self.hand.offset;
        let applied = match slot {
            0 => self.pat(sec, h, offset),
            _ => self.pmt(sec, h, pid, offset),
        };
        if let Some(entries) = applied {
            self.table_debt += self.table_cost(entries);
        }
    }

    /// The rest of the table applied last, one event at a time.
    #[inline(never)]
    fn table_step<'d>(&mut self) -> Option<Ready<'d>> {
        match std::mem::replace(&mut self.table, Table::Idle) {
            Table::Idle => None,
            Table::Pat => Some(Ready::Pat),
            Table::Pmt { program } => Some(Ready::Pmt { program }),
            Table::Follow { program, slot } => {
                if let Some(slot) = self.next_gone(program, slot) {
                    self.table = Table::Follow { program, slot: slot + 1 };
                    return Some(Ready::Unit { slot, body: Body::Buffer });
                }
                self.follow(program);
                self.rebuild(self.hand.offset);
                self.table = Table::Pmt { program };
                None
            }
        }
    }

    /// An upper bound on the loop steps and anomaly events of a table of `entries` rows in
    /// `pat` or `pmt`, `follow` and `rebuild`, plus [`TABLE_WORK_BASE`]. Taken after the rebuild,
    /// which ran on the programs and streams it leaves.
    fn table_cost(&self, entries: usize) -> u64 {
        let limits = &self.cfg.limits;
        let (per, max_programs) =
            (usize::from(limits.max_streams_per_program), usize::from(limits.max_programs));
        let (programs, pes, psi) = (self.programs.len(), self.pes.len(), self.psi_slots.len());
        let streams: usize =
            self.programs.iter().map(|program| usize::from(program.stream_count)).sum();
        // A PAT row scans the programs three times and may report, the old programs are swept
        // twice, a PMT looks up its program and keeps its old map, and the section is read once
        // for its CRC and descriptors.
        let section = usize::from(limits.max_section_bytes);
        let rows = entries * (3 * max_programs + 2) + 2 * max_programs + per + section;
        // Each slot scans both maps and may end a unit, each old stream scans three times.
        let follow = pes * (2 * per + 1) + per * (3 * per + 1);
        // The old route list, the sweeps, the dropped map sweep and two slot scans per program,
        // and per stream two PES slot scans and a report.
        let rebuild = self.routed.capacity()
            + 2 * (psi + pes)
            + 3 * psi * programs
            + programs
            + streams * (2 * pes + 2);
        TABLE_WORK_BASE + (rows + follow + rebuild) as u64
    }

    /// Keeps `sec` as the latest of its slot, so the last table read wins once the debt allows.
    fn hold(&mut self, slot: usize, pid: u16, sec: &[u8]) {
        let max = usize::from(self.cfg.limits.max_section_bytes);
        let start = slot * max;
        let (Some(area), Some(held)) =
            (self.held_buf.get_mut(start..start + sec.len()), self.held.get_mut(slot))
        else {
            return;
        };
        area.copy_from_slice(sec);
        if held.1 == 0 {
            self.held_count += 1;
        }
        *held = (pid, sec.len() as u16);
    }

    /// Applies the first held table, the PAT ahead of the maps.
    #[inline(never)]
    fn release_held(&mut self) {
        let Some(slot) = self.held.iter().position(|held| held.1 > 0) else {
            self.held_count = 0;
            return;
        };
        let max = usize::from(self.cfg.limits.max_section_bytes);
        let (pid, len) = std::mem::take(&mut self.held[slot]);
        self.held_count -= 1;
        // A map PID the PAT has since dropped has no table to apply.
        let routed = self.psi_slots.get(slot).is_some_and(|psi| psi.used && psi.pid == pid);
        let buf = std::mem::take(&mut self.held_buf);
        let sec = buf.get(slot * max..slot * max + usize::from(len)).unwrap_or(&[]);
        if let (true, Ok(h)) = (slot == 0 || routed, check_section(sec)) {
            self.apply_table(slot, pid, sec, &h);
        }
        self.held_buf = buf;
    }

    /// H.222.0 2.4.4.3.
    /// The rows of a table applied, `None` when nothing changed.
    fn pat(&mut self, sec: &[u8], h: &SectionHeader, offset: u64) -> Option<usize> {
        if h.section_number != 0 {
            let detail = u32::from(h.section_number);
            note(
                &mut self.stats,
                &mut self.raised,
                AnomalyKind::PatSectionIgnored,
                PID_PAT,
                offset,
                detail,
            );
            return None;
        }
        // The CRC is compared too, some sources change the table without a new version.
        if self.pat_seen && self.pat_version == h.version && self.pat_crc == h.crc {
            return None;
        }
        let Ok(rows) = pat_rows(sec) else {
            note(&mut self.stats, &mut self.raised, AnomalyKind::PsiMalformed, PID_PAT, offset, 0);
            return None;
        };
        self.pat_seen = true;
        self.pat_version = h.version;
        self.pat_crc = h.crc;
        self.transport_stream_id = h.id;
        // Renumbered or left out for a while its streams mostly stay on their PIDs, so its last
        // map holds until the program is listed again.
        let listed = |number| rows.iter().any(|row| pat_entry(row).program_number == number);
        if self.only.is_some_and(|number| !listed(number)) && !self.programs.is_empty() {
            return None;
        }

        // Programs keeping number and map PID keep their map, the rest free their block first.
        for old in &mut self.programs {
            old.keep = rows
                .iter()
                .map(pat_entry)
                .any(|e| e.program_number == old.number && e.pid == old.pmt_pid);
            if !old.keep {
                self.free_blocks.push(old.block);
                old.block = BLOCK_NONE;
            }
        }
        let max = usize::from(self.cfg.limits.max_programs);
        let mut network_pid = PID_NULL;
        let mut ignored = 0u32;
        self.programs_next.clear();
        for e in rows.iter().map(pat_entry) {
            if e.program_number == 0 {
                network_pid = e.pid;
                continue;
            }
            if self.only.is_some_and(|number| number != e.program_number) {
                continue;
            }
            // 2.4.4.5, map PIDs are assignable and a program_number appears once per table.
            if !pid_is_assignable(e.pid)
                || self.programs_next.iter().any(|p| p.number == e.program_number)
            {
                note(
                    &mut self.stats,
                    &mut self.raised,
                    AnomalyKind::PsiMalformed,
                    e.pid,
                    offset,
                    u32::from(e.program_number),
                );
                continue;
            }
            if self.programs_next.len() >= max {
                ignored += 1;
                continue;
            }
            let kept = self
                .programs
                .iter_mut()
                .find(|p| p.keep && p.number == e.program_number && p.pmt_pid == e.pid);
            let program = match kept {
                Some(old) => {
                    old.keep = false;
                    *old
                }
                None => {
                    let Some(block) = self.free_blocks.pop() else {
                        ignored += 1;
                        continue;
                    };
                    let rows = (usize::from(block) + 1)
                        * usize::from(self.cfg.limits.max_streams_per_program);
                    if rows > self.streams.len() {
                        self.streams.resize(rows, stream_info(0, PID_NULL, &[]));
                    }
                    Program {
                        registration: 0,
                        number: e.program_number,
                        pmt_pid: e.pid,
                        pcr_pid: PID_NULL,
                        version: 0,
                        mapped: false,
                        nth: 0,
                        stream_count: 0,
                        block,
                        seen_crc: 0,
                        seen_version: 0,
                        seen: false,
                        keep: false,
                    }
                }
            };
            self.programs_next.push(program);
        }
        // Kept programs that the limit pushed out after all.
        for old in &self.programs {
            if old.keep {
                self.free_blocks.push(old.block);
            }
        }
        std::mem::swap(&mut self.programs, &mut self.programs_next);
        self.network_pid = network_pid;
        if ignored > 0 {
            note(
                &mut self.stats,
                &mut self.raised,
                AnomalyKind::ProgramLimit,
                PID_PAT,
                offset,
                ignored,
            );
        }
        self.rebuild(offset);
        self.table = Table::Pat;
        Some(rows.len())
    }

    /// H.222.0 2.4.4.8. The streams of a table applied, `None` when nothing changed.
    fn pmt(&mut self, sec: &[u8], h: &SectionHeader, pid: u16, offset: u64) -> Option<usize> {
        let Some(index) = self.programs.iter().position(|p| p.number == h.id && p.pmt_pid == pid)
        else {
            self.stats.other_sections += 1;
            return None;
        };
        let p = &mut self.programs[index];
        if p.seen && p.seen_version == h.version && p.seen_crc == h.crc {
            return None;
        }
        // Remembered even when rejected below, so a broken table is reported once.
        p.seen = true;
        p.seen_version = h.version;
        p.seen_crc = h.crc;
        // 2.4.4.9, a program definition is a single section numbered zero.
        let head = match pmt_head(sec) {
            Ok(head) if h.section_number == 0 => head,
            _ => {
                note(
                    &mut self.stats,
                    &mut self.raised,
                    AnomalyKind::PsiMalformed,
                    pid,
                    offset,
                    u32::from(h.id),
                );
                return None;
            }
        };
        let per = usize::from(self.cfg.limits.max_streams_per_program);
        let start = usize::from(p.block) * per;
        let area = self.streams.get_mut(start..start + per)?;
        self.was.clear();
        if p.mapped {
            let old = &area[..usize::from(p.stream_count).min(per)];
            self.was.extend(old.iter().map(|s| (s.pid, s.stream_type)));
        }
        let mut count = 0;
        let mut parsed = 0;
        let mut ignored = 0u32;
        let mut truncated = false;
        let mut rest = head.streams;
        while let Some(es) = next_es(&mut rest) {
            parsed += 1;
            if !pid_is_assignable(es.pid) {
                note(
                    &mut self.stats,
                    &mut self.raised,
                    AnomalyKind::PsiMalformed,
                    es.pid,
                    offset,
                    u32::from(h.id),
                );
                continue;
            }
            if count == per {
                ignored += 1;
                continue;
            }
            let info = stream_info(es.stream_type, es.pid, es.info);
            truncated |= info.flags & SF_DESCRIPTORS_TRUNCATED != 0;
            if info.encryption != Encryption::None {
                let detail = u32::from(es.stream_type);
                note(
                    &mut self.stats,
                    &mut self.raised,
                    AnomalyKind::EncryptedStream,
                    es.pid,
                    offset,
                    detail,
                );
            }
            area[count] = info;
            count += 1;
        }
        p.pcr_pid = head.pcr_pid;
        p.registration = registration_of(head.program_info);
        p.version = h.version;
        if !p.mapped {
            p.nth = self.maps;
            self.maps = self.maps.saturating_add(1);
        }
        p.mapped = true;
        p.stream_count = count as u16;
        if ignored > 0 {
            note(&mut self.stats, &mut self.raised, AnomalyKind::StreamLimit, pid, offset, ignored);
        }
        if truncated {
            note(
                &mut self.stats,
                &mut self.raised,
                AnomalyKind::DescriptorTruncated,
                pid,
                offset,
                u32::from(h.id),
            );
        }
        self.table = Table::Follow { program: index as u16, slot: 0 };
        Some(parsed)
    }

    /// The next slot from `from` on whose unbounded unit in progress ends as the new map left its
    /// PID out.
    fn next_gone(&mut self, program: u16, from: u16) -> Option<u16> {
        let now = self.streams(self.programs.get(usize::from(program))?);
        let slot = self.pes.iter().enumerate().skip(usize::from(from)).position(|(_, s)| {
            self.was.iter().any(|w| w.0 == s.pid)
                && !now.iter().any(|n| n.pid == s.pid)
                && s.state == PesState::Payload
                && !s.bounded
        })? + usize::from(from);
        self.pes.get_mut(slot)?.state = PesState::Free;
        Some(slot as u16)
    }

    /// A selected stream the new map of the program moved to another PID is selected there, the
    /// one of its stream type at its place among that type's streams, unless that PID was told.
    fn follow(&mut self, program: u16) {
        let per = usize::from(self.cfg.limits.max_streams_per_program);
        let Some(p) = self.programs.get(usize::from(program)) else { return };
        let start = usize::from(p.block) * per;
        let Some(now) = self.streams.get(start..start + usize::from(p.stream_count)) else {
            return;
        };
        for (n, &(pid, kind)) in self.was.iter().enumerate() {
            let on = self.pids.get(usize::from(pid)).is_some_and(|e| e.flags & EF_ON != 0);
            if !on || now.iter().any(|s| s.pid == pid) {
                continue;
            }
            let nth = self.was[..n].iter().filter(|w| w.1 == kind).count();
            let Some(to) = now.iter().filter(|s| s.stream_type == kind).nth(nth) else { continue };
            if let Some(e) = self.pids.get_mut(usize::from(to.pid))
                && e.flags & (EF_ON | EF_OFF) == 0
            {
                e.flags |= EF_ON;
            }
        }
    }

    /// Slots of PIDs still in use keep their state, the rest are released.
    fn rebuild(&mut self, offset: u64) {
        self.map_dirty = false;
        let select_all = self.cfg.select_all;
        let per = usize::from(self.cfg.limits.max_streams_per_program);
        let reserve = self.cfg.limits.pes_reserve_bytes.max(MIN_PES_BYTES) as usize;
        for &pid in &self.routed {
            if let Some(e) = self.pids.get_mut(usize::from(pid)) {
                e.kind = KIND_NONE;
                e.flags &= !EF_PCR;
            }
        }
        self.routed.clear();
        for s in &mut self.psi_slots {
            s.wanted = false;
        }
        for s in &mut self.pes {
            s.wanted = false;
        }
        if let (Some(e), Some(s)) =
            (self.pids.get_mut(usize::from(PID_PAT)), self.psi_slots.get_mut(0))
        {
            e.kind = KIND_PSI;
            e.slot = 0;
            s.wanted = true;
            self.routed.push(PID_PAT);
        }
        // Free slots of dropped map PIDs first so a full PAT swap finds room.
        for s in self.psi_slots.iter_mut().skip(1) {
            if s.used && !self.programs.iter().any(|p| p.pmt_pid == s.pid) {
                s.used = false;
                s.len = 0;
            }
        }
        // Several programs may share a map PID (2.4.4.8).
        for p in &self.programs {
            let Some(e) = self.pids.get_mut(usize::from(p.pmt_pid)) else { continue };
            if e.kind == KIND_PSI {
                continue;
            }
            let found = self
                .psi_slots
                .iter()
                .position(|s| s.used && s.pid == p.pmt_pid)
                .or_else(|| self.psi_slots.iter().position(|s| !s.used));
            // There is one slot per program plus the PAT, so one is always free.
            let Some(i) = found else { continue };
            let s = &mut self.psi_slots[i];
            if !s.used {
                s.used = true;
                s.pid = p.pmt_pid;
                s.len = 0;
            }
            s.wanted = true;
            e.kind = KIND_PSI;
            e.slot = i as u16;
            debug_assert!(self.routed.len() < self.routed.capacity());
            self.routed.push(p.pmt_pid);
        }
        for p in &self.programs {
            if !p.mapped {
                continue;
            }
            if let Some(e) = self.pids.get_mut(usize::from(p.pcr_pid))
                && p.pcr_pid != PID_NULL
                && e.flags & EF_PCR == 0
            {
                e.flags |= EF_PCR;
                debug_assert!(self.routed.len() < self.routed.capacity());
                self.routed.push(p.pcr_pid);
            }
            let start = usize::from(p.block) * per;
            let Some(streams) =
                self.streams.get(start..start + usize::from(p.stream_count).min(per))
            else {
                continue;
            };
            for info in streams {
                let Some(e) = self.pids.get_mut(usize::from(info.pid)) else { continue };
                if e.kind == KIND_PSI {
                    note(
                        &mut self.stats,
                        &mut self.raised,
                        AnomalyKind::PidConflict,
                        info.pid,
                        offset,
                        u32::from(p.number),
                    );
                    continue;
                }
                // Nothing downstream can use an encrypted stream unless it asked for it.
                let encrypted = info.encryption != Encryption::None;
                let selected =
                    e.flags & EF_ON != 0 || (select_all && !encrypted && e.flags & EF_OFF == 0);
                // A PID shared by two programs is reassembled once.
                if e.kind == KIND_PES || !selected || !carries_pes(info.stream_type) {
                    continue;
                }
                let found = self
                    .pes
                    .iter()
                    .position(|s| s.state != PesState::Free && s.pid == info.pid)
                    .or_else(|| self.pes.iter().position(|s| s.state == PesState::Free));
                let Some(i) = found else {
                    note(
                        &mut self.stats,
                        &mut self.raised,
                        AnomalyKind::PesPidLimit,
                        info.pid,
                        offset,
                        0,
                    );
                    continue;
                };
                let s = &mut self.pes[i];
                if s.state == PesState::Free {
                    s.buf.clear();
                    if s.buf.try_reserve_exact(reserve).is_err() {
                        note(
                            &mut self.stats,
                            &mut self.raised,
                            AnomalyKind::PesAlloc,
                            info.pid,
                            offset,
                            0,
                        );
                        continue;
                    }
                    s.state = PesState::Idle;
                    s.pid = info.pid;
                    s.pending = 0;
                }
                s.wanted = true;
                s.always = if encrypted { UF_ENCRYPTED } else { 0 };
                e.kind = KIND_PES;
                e.slot = i as u16;
                debug_assert!(self.routed.len() < self.routed.capacity());
                self.routed.push(info.pid);
            }
        }
        for s in self.psi_slots.iter_mut().skip(1) {
            if s.used && !s.wanted {
                s.used = false;
                s.len = 0;
            }
        }
        for s in &mut self.pes {
            if s.state != PesState::Free && !s.wanted {
                s.state = PesState::Free;
                s.buf.clear();
                // A freed slot keeps only the warm reserve.
                s.buf.shrink_to(reserve);
            }
        }
    }
}
