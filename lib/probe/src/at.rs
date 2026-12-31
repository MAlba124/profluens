// App-side setup before any pipeline, the buffers of one open.
#![allow(clippy::disallowed_methods)]

use std::mem::take;
use std::sync::Arc;

use profluens_containers::avi::{AviIndex, Idx1At, Idx1Body};
use profluens_containers::bare::{BareHead, BareKind, RawTags};
use profluens_containers::mkv::CuesAt;
use profluens_containers::mkv::walk::{self, MetaOwned};
use profluens_containers::mp4::chapters::{ChapterTrack, TextAt};
use profluens_containers::mp4::frag::{Tail, TailAt};
use profluens_core::fetch::{Fetch, Need, Step};

use crate::parts::{Chapters, Index, Meta};
use crate::plus::{self, Key};
use crate::sniff::head::{AviHeadAt, MkvHead, MkvHeadAt, Mp4HeadOwned};
use crate::sniff::sparse::{Mp4SparseAt, Sparse};
use crate::sniff::{Kind, PREFIX_LEN, probe};
use crate::{
    Caps, Desc, OpenError, Opened, Span, Want, avi, bare, flv, mkv, mp4, ogg, ps, ts, wav,
};

/// The read in flight, or the inner machine that asks the next one.
enum Stage {
    Start,
    /// The first read into the window.
    Window,
    /// The window grown past `from`, an Ogg comment or the FLV head.
    Grow {
        from: usize,
    },
    /// The file from `tail_at` to its end.
    Tail,
    MkvHead(MkvHeadAt),
    Cues(CuesAt),
    Meta(Box<MetaOwned<Arc<[u8]>>>),
    Mp4Head(Mp4HeadOwned),
    /// An MP4's head without its sample tables, [`Caps::sparse_moov`].
    Mp4Sparse(Box<Mp4SparseAt>),
    /// The `mfra` and the last `moof` of a fragmented MP4 whose head states no length.
    Mp4Tail(Box<TailAt>),
    /// The samples of an MP4's chapter track.
    Chapters(Box<TextAt>),
    AviHead(AviHeadAt),
    Idx1(Idx1At),
    Bare(Box<profluens_containers::bare::OpenAt>),
    /// A first key unit past the `pre` bytes of it held, or the bytes a Matroska walk wants, for
    /// [`crate::TrackDesc::hdr10plus`] and a VP9 track's depth and chroma.
    Key {
        pre: usize,
    },
    /// The head of a Matroska file's first Cluster, for [`Opened::start_ns`].
    Begin,
    Done,
}

/// What a Matroska open carries between its reads.
#[derive(Default)]
struct MkvPart {
    /// The TrackUID of each described track, in their order.
    uids: Vec<u64>,
    /// Where the SeekHead puts the Cues, when they are wanted.
    cues_at: Option<u64>,
    /// The head parsed, the Cues joining it once read.
    parsed: profluens_containers::mkv::Parsed,
    /// The Tags, the Attachments and the Chapters by the head, its SeekHead or the head walk
    /// past a cut.
    passed: mkv::Passed,
}

/// Opens a file of `len` bytes of any container pf reads, its tracks, the head its demuxer
/// starts from and what [`Want`] asks for. One window read seeds the sniff and every head that
/// fits in it, the inner machines read only past what is held. Matroska Cues and Tags near the
/// end come in one read.
pub struct OpenAt {
    len: u64,
    want: Want,
    caps: Caps,
    stage: Stage,
    got: usize,
    kind: Kind,
    /// The file's first bytes, kept while nothing owns them. Needs inside them or the head are
    /// answered from them.
    window: Vec<u8>,
    /// The file from `tail_at` to its end, Needs inside it are answered from it.
    tail: Vec<u8>,
    tail_at: u64,
    head: Arc<[u8]>,
    /// Whether the head is the file's first bytes, an MP4 head read past the window has its
    /// trailing `moov` appended.
    head_prefix: bool,
    desc: Desc,
    duration: u64,
    start: u64,
    index: Index,
    meta: Meta,
    chapters: Chapters,
    chapter_track: ChapterTrack,
    mkv: MkvPart,
    ogg: Option<ogg::Scan>,
    /// Where an AVI's `movi` lies, for the reads behind its head.
    movi: Option<profluens_containers::avi::MoviLocation>,
    /// A transport stream's packets as the window and the tail are read.
    ts: Option<Box<ts::Scan>>,
    /// The first key units still to read, the last first.
    keys: Vec<Key>,
    /// The key unit read, from its first byte.
    key: Vec<u8>,
    /// A Matroska first Cluster walked for its video tracks' first blocks.
    walk: Option<mkv::Walk>,
    /// Where the walk's last read, held in `key`, starts.
    key_at: u64,
    /// The walk's last read came back short, nothing lies past it.
    key_short: bool,
    /// The first Cluster of a Matroska file while its Timestamp is not read.
    begin: Option<u64>,
    /// Where that Cluster ends, 0 where none was met.
    begin_end: u64,
}

/// The read of a first Cluster's Timestamp, room for the elements ahead of it.
pub(crate) const BEGIN_READ: usize = 4 << 10;

impl OpenAt {
    pub fn new(len: u64, want: Want, caps: Caps) -> OpenAt {
        OpenAt {
            len,
            want,
            caps,
            stage: Stage::Start,
            got: 0,
            kind: Kind::Mkv,
            window: Vec::new(),
            tail: Vec::new(),
            tail_at: 0,
            head: Arc::from(&[][..]),
            head_prefix: true,
            desc: Desc::default(),
            duration: 0,
            start: 0,
            index: Index::None,
            meta: Meta::None,
            chapters: Chapters::None,
            chapter_track: ChapterTrack::default(),
            mkv: MkvPart::default(),
            ogg: None,
            movi: None,
            ts: None,
            keys: Vec::new(),
            key: Vec::new(),
            walk: None,
            key_at: 0,
            key_short: false,
            begin: None,
            begin_end: 0,
        }
    }

    /// The stage after its read, the next read, None once opened.
    fn step(&mut self) -> Result<Option<Need>, OpenError> {
        loop {
            let next = match &mut self.stage {
                Stage::Start => self.start(),
                Stage::Window => {
                    self.short_ends(0, self.window.len());
                    self.window.truncate(self.got);
                    self.sniff()
                }
                Stage::Grow { from } => {
                    let from = *from;
                    self.short_ends(from as u64, self.window.len() - from);
                    self.window.truncate(from + self.got);
                    self.grown(from)
                }
                Stage::Tail => {
                    self.short_ends(self.tail_at, self.tail.len());
                    self.tail.truncate(self.got);
                    match self.kind {
                        Kind::Ogg => self.ogg_done(),
                        Kind::Ts => self.ts_done(),
                        Kind::Ps => self.ps_done(),
                        Kind::Wav => self.wav_done(),
                        _ => self.mkv_cues(),
                    }
                }
                Stage::MkvHead(m) => match m.poll().map_err(OpenError::MkvHead)? {
                    Step::Need(n) => return Ok(Some(n)),
                    Step::Done(h) => self.mkv_head(h),
                },
                Stage::Cues(m) => match m.poll() {
                    Ok(Step::Need(n)) => return Ok(Some(n)),
                    Ok(Step::Done(ix)) => self.mkv_cued(ix.cues, ix.at),
                    Err(e) => match e {},
                },
                Stage::Meta(m) => match m.poll() {
                    Ok(Step::Need(n)) => return Ok(Some(n)),
                    Ok(Step::Done(meta)) => self.mkv_meta_done(meta),
                    Err(e) => match e {},
                },
                Stage::Mp4Head(m) => match m.poll().map_err(OpenError::Mp4Head)? {
                    Step::Need(n) => return Ok(Some(n)),
                    Step::Done(head) => {
                        // the window back, still the file's first bytes, for the key samples
                        if let Stage::Mp4Head(m) = std::mem::replace(&mut self.stage, Stage::Start)
                        {
                            self.window = m.into_window();
                        }
                        self.mp4(Arc::from(head))
                    }
                },
                Stage::Mp4Sparse(m) => match m.poll() {
                    Ok(Step::Need(n)) => return Ok(Some(n)),
                    Ok(Step::Done(sparse)) => {
                        if let Stage::Mp4Sparse(m) =
                            std::mem::replace(&mut self.stage, Stage::Start)
                        {
                            self.window = m.into_window();
                        }
                        self.mp4_sparse(sparse)
                    }
                    Err(e) => match e {},
                },
                Stage::Mp4Tail(m) => match m.poll() {
                    Ok(Step::Need(n)) => return Ok(Some(n)),
                    Ok(Step::Done(tail)) => self.mp4_described(&tail),
                    Err(e) => match e {},
                },
                Stage::Chapters(m) => match m.poll() {
                    Ok(Step::Need(n)) => return Ok(Some(n)),
                    Ok(Step::Done(track)) => {
                        self.chapter_track = track;
                        self.key_next()
                    }
                    Err(e) => match e {},
                },
                Stage::AviHead(m) => match m.poll().map_err(OpenError::AviHead)? {
                    Step::Need(n) => return Ok(Some(n)),
                    Step::Done(head) => self.avi(Arc::from(head)),
                },
                Stage::Idx1(m) => match m.poll() {
                    Ok(Step::Need(n)) => return Ok(Some(n)),
                    Ok(Step::Done(idx1)) => self.avi_index(idx1),
                    Err(e) => match e {},
                },
                Stage::Bare(m) => match m.poll().map_err(OpenError::bare)? {
                    Step::Need(n) => return Ok(Some(n)),
                    Step::Done((h, raw)) => self.bare(h, raw),
                },
                Stage::Key { pre } => {
                    let pre = *pre;
                    self.key_short = pre + self.got < self.key.len();
                    self.key.truncate(pre + self.got);
                    self.key_read()
                }
                Stage::Begin => self.begin_done(),
                Stage::Done => return Ok(None),
            }?;
            if next.is_some() {
                return Ok(next);
            }
        }
    }

    /// A read of `asked` bytes from `at` that came back short is the file's end, the length
    /// stated past it was stale or wrong and nothing past it is asked again.
    fn short_ends(&mut self, at: u64, asked: usize) {
        if self.got < asked {
            self.len = self.len.min(at.saturating_add(self.got as u64));
        }
    }

    fn done(&mut self) -> Result<Option<Need>, OpenError> {
        self.stage = Stage::Done;
        Ok(None)
    }

    fn start(&mut self) -> Result<Option<Need>, OpenError> {
        let n = usize::try_from(self.len).map_or(self.caps.window, |l| l.min(self.caps.window));
        self.window.clear();
        self.window.resize(n, 0);
        (self.stage, self.got) = (Stage::Window, 0);
        Ok((n > 0).then_some(Need { at: 0, len: n }))
    }

    /// The window grown to `to` bytes, the read of what is past it.
    fn grow(&mut self, to: usize) -> Option<Need> {
        let from = self.window.len();
        self.window.resize(to, 0);
        self.stage = Stage::Grow { from };
        Some(Need { at: from as u64, len: to - from })
    }

    /// The file from `at` to its end into the tail.
    fn read_tail(&mut self, at: u64) -> Option<Need> {
        self.read_tail_n(at, (self.len - at) as usize)
    }

    /// `n` bytes of the file from `at` into the tail.
    fn read_tail_n(&mut self, at: u64, n: usize) -> Option<Need> {
        (self.tail_at, self.stage) = (at, Stage::Tail);
        self.tail.clear();
        self.tail.resize(n, 0);
        Some(Need { at, len: n })
    }

    /// The bytes held from `at` on, and whether they run to the end of the file. The window
    /// and the head both start the file, the longer of them is looked in.
    fn held_from(&self, at: u64) -> Option<(&[u8], bool)> {
        let front = match self.window.len() >= self.head.len() || !self.head_prefix {
            true => &self.window[..],
            false => &self.head[..],
        };
        let whole = front.len() as u64 == self.len;
        if at < front.len() as u64 || (whole && at == self.len) {
            return Some((&front[at as usize..], whole));
        }
        let from = at.checked_sub(self.tail_at)?;
        let tail_eof = self.tail_at.saturating_add(self.tail.len() as u64) >= self.len;
        let in_tail = !self.tail.is_empty()
            && (from < self.tail.len() as u64 || (tail_eof && from == self.tail.len() as u64));
        in_tail.then(|| (&self.tail[from as usize..], tail_eof))
    }

    fn sniff(&mut self) -> Result<Option<Need>, OpenError> {
        let prefix = &self.window[..self.window.len().min(PREFIX_LEN)];
        self.kind = probe(prefix).map_err(OpenError::Unknown)?;
        let max = usize::try_from(self.caps.max_head).unwrap_or(usize::MAX);
        match self.kind {
            Kind::Mkv => match mkv::head_in(&self.window, self.caps.max_head) {
                Some((n, first_cluster, passed)) => {
                    let head = Arc::from(&self.window[..n]);
                    self.mkv_described(head, &[], first_cluster, passed)
                }
                None => {
                    // kept past the head, which ends before Attachments the meta walk reads
                    let m = MkvHeadAt::with_window(self.caps.max_head, self.window.clone())
                        .with_len(self.len);
                    self.stage = Stage::MkvHead(m);
                    Ok(None)
                }
            },
            Kind::Mp4 => match mp4::head_in(&self.window, self.len) {
                Some(n) => self.mp4(Arc::from(&self.window[..n])),
                None => {
                    self.head_prefix = false;
                    let window = take(&mut self.window);
                    self.stage = match self.caps.sparse_moov && self.want == Want::TRACKS {
                        true => Stage::Mp4Sparse(Box::new(Mp4SparseAt::new(window, self.len))),
                        false => Stage::Mp4Head(Mp4HeadOwned::new(window, self.len)),
                    };
                    Ok(None)
                }
            },
            Kind::Avi => match avi::movi_in(&self.window, max) {
                Some(n) => self.avi(Arc::from(&self.window[..n])),
                None => {
                    self.stage =
                        Stage::AviHead(AviHeadAt::with_window(max, take(&mut self.window)));
                    Ok(None)
                }
            },
            Kind::Ogg => {
                let mut scan = ogg::Scan::new();
                scan.push(&self.window, &mut self.desc, self.want.meta || self.want.chapters);
                self.ogg = Some(scan);
                self.ogg_more()
            }
            Kind::Flv => self.flv_more(),
            Kind::Ts => {
                let mut scan = ts::Scan::new()?;
                scan.push(&self.window, 0);
                self.ts = Some(Box::new(scan));
                self.ts_more()
            }
            Kind::Ps => self.ps_more(),
            Kind::Flac
            | Kind::Mp3
            | Kind::AdtsAac
            | Kind::Wav
            | Kind::Ac3
            | Kind::Eac3
            | Kind::Dts => {
                let bk = match self.kind {
                    Kind::Flac => BareKind::Flac,
                    Kind::Mp3 => BareKind::Mp3,
                    Kind::Wav => BareKind::Wav,
                    Kind::Ac3 => BareKind::Ac3,
                    Kind::Eac3 => BareKind::Eac3,
                    Kind::Dts => BareKind::Dts,
                    _ => BareKind::Adts,
                };
                let m = profluens_containers::bare::OpenAt::with_head(
                    self.len,
                    bk,
                    take(&mut self.window),
                )
                .with_pictures(self.want.meta);
                self.stage = Stage::Bare(Box::new(m));
                Ok(None)
            }
        }
    }

    fn grown(&mut self, from: usize) -> Result<Option<Need>, OpenError> {
        match (self.kind, self.ogg.as_mut()) {
            (Kind::Ogg, Some(scan)) => {
                scan.push(
                    &self.window[from..],
                    &mut self.desc,
                    self.want.meta || self.want.chapters,
                );
                self.ogg_more()
            }
            (Kind::Avi, _) => {
                self.avi_heads();
                self.avi_tail()
            }
            (Kind::Ts, _) => {
                if let Some(scan) = self.ts.as_mut() {
                    scan.push(&self.window, from);
                }
                self.ts_more()
            }
            (Kind::Ps, _) => self.ps_tail(),
            _ => self.flv_done(),
        }
    }

    fn mkv_head(&mut self, h: MkvHead) -> Result<Option<Need>, OpenError> {
        self.begin_end = h.first_end;
        let passed = mkv::Passed {
            tags: h.tags,
            attachments: h.attachments,
            chapters: h.chapters,
            damaged: h.damaged,
        };
        self.mkv_described(Arc::from(h.head), &h.behind, h.first_cluster, passed)
    }

    /// The tracks of `head`, then one read of the Cues and Tags near the end when nothing holds
    /// them.
    fn mkv_described(
        &mut self,
        head: Arc<[u8]>,
        behind: &[u8],
        first_cluster: u64,
        walked: mkv::Passed,
    ) -> Result<Option<Need>, OpenError> {
        let mut parsed = mkv::parse(&head, behind)?;
        parsed.first_cluster = first_cluster;
        if walked.damaged {
            parsed.behind_damage(head.len() as u64);
        }
        if let Some(ix) = parsed.index.as_mut() {
            ix.tags = ix.tags.or(walked.tags);
            ix.attachments = ix.attachments.or(walked.attachments);
            ix.chapters = ix.chapters.or(walked.chapters);
        }
        let (duration, uids) = mkv::describe(&parsed, &mut self.desc)?;
        let (cues, passed) = mkv::places(&parsed);
        let (len, want) = (self.len, self.want);
        let cues_at = cues.filter(|_| want.index);
        self.mkv = MkvPart { uids, cues_at, parsed, passed };
        (self.duration, self.head) = (duration, head);
        let held = (self.window.len() as u64).max(self.head.len() as u64);
        // When playback skips attachments and SeekHead omits them, avoid tail prefetch reads
        // that could pull an unlisted Attachments element from a gap or before EOF.
        if !want.meta && want.chapters && passed.attachments.is_none() {
            return self.mkv_cues();
        }
        let tags_at =
            passed.tags.filter(|_| want.meta || (want.chapters && passed.chapters.is_some()));
        let att_at = passed.attachments.filter(|_| want.meta);
        let chap_at = passed.chapters.filter(|_| want.meta || want.chapters);
        let tail_end_for = |pos: u64| match passed.attachments {
            Some(att) if !want.meta && att > pos => att.min(len),
            _ => len,
        };
        let far = [self.mkv.cues_at, tags_at, att_at, chap_at].into_iter().flatten();
        let far = far
            .filter(|&pos| {
                pos >= held && pos < len && tail_end_for(pos) - pos <= self.caps.max_tail
            })
            .min();
        match far {
            Some(at) => {
                let tail_end = tail_end_for(at);
                Ok(self.read_tail_n(at, (tail_end - at) as usize))
            }
            None => self.mkv_cues(),
        }
    }

    fn mkv_cues(&mut self) -> Result<Option<Need>, OpenError> {
        let Some(at) = self.mkv.cues_at else { return self.mkv_meta() };
        let max = self.caps.max_cues;
        let parsed = &self.mkv.parsed;
        let held = self.held_from(at).and_then(|(b, eof)| mkv::cues_in(b, eof, max, parsed));
        match held {
            Some(cues) => {
                let at = (!cues.is_empty()).then_some(at);
                self.mkv_cued(cues, at)
            }
            None => {
                self.stage = Stage::Cues(CuesAt::of(parsed, max));
                Ok(None)
            }
        }
    }

    fn mkv_cued(
        &mut self,
        cues: profluens_containers::mkv::Cues,
        at: Option<u64>,
    ) -> Result<Option<Need>, OpenError> {
        (self.mkv.parsed.cues, self.mkv.parsed.cued_at) = (Arc::new(cues), at);
        self.mkv_meta()
    }

    fn mkv_meta(&mut self) -> Result<Option<Need>, OpenError> {
        let passed = self.mkv.passed;
        if !self.want.meta {
            if !self.want.chapters || passed.chapters.is_none() {
                return self.mkv_done();
            }
            let walker = MetaOwned::new(Arc::clone(&self.head), self.caps.max_tags, 0, 0)
                .with_places(passed.tags, None)
                .with_chapters(passed.chapters);
            self.stage = Stage::Meta(Box::new(walker));
            return Ok(None);
        }
        let Caps { max_tags, max_picture, max_picture_total, .. } = self.caps;
        let m = MetaOwned::new(Arc::clone(&self.head), max_tags, max_picture, max_picture_total)
            .with_places(passed.tags, passed.attachments)
            .with_chapters(passed.chapters);
        self.stage = Stage::Meta(Box::new(m));
        Ok(None)
    }

    /// The bitrates and durations the statistics tags state for tracks whose head states none.
    fn mkv_meta_done(&mut self, meta: walk::Meta) -> Result<Option<Need>, OpenError> {
        if self.want.meta {
            if !meta.tags.is_empty() {
                for (track, &uid) in self.desc.tracks.iter_mut().zip(&self.mkv.uids) {
                    if track.bitrate == 0 && uid != 0 {
                        track.bitrate =
                            profluens_containers::mkv::tags::bitrate_of(&meta.tags, uid)
                                .unwrap_or(0);
                    }
                    if track.duration_ns == 0 && uid != 0 {
                        track.duration_ns =
                            profluens_containers::mkv::tags::duration_of(&meta.tags, uid)
                                .unwrap_or(0);
                    }
                }
            }
            self.meta = Meta::Mkv(meta);
        } else {
            self.chapters = Chapters::Mkv { chapters: meta.chapters, tags: meta.tags };
        }
        self.mkv_done()
    }

    fn mkv_done(&mut self) -> Result<Option<Need>, OpenError> {
        let first = self.mkv.parsed.first_cluster;
        if first > 0 && first < self.len {
            let hdr10plus = self.want.hdr10plus;
            self.walk = Some(mkv::Walk::new(first, self.len, &self.desc.tracks, hdr10plus));
        }
        self.index = Index::Mkv(Arc::new(take(&mut self.mkv.parsed)));
        self.begin = Some(first).filter(|&at| self.want.index && at > 0 && at < self.len);
        if let Some(held) = self.begin.and_then(|at| Some(self.held_from(at)?.0)) {
            let start = self.begins(held);
            let end = mkv::cluster_len(held).map(|len| first.saturating_add(len));
            self.begin_end = end.unwrap_or(self.begin_end);
            if let Some(start) = start {
                (self.start, self.begin) = (start, None);
            }
        }
        self.begin = self.begin.filter(|&at| self.begin_end > at);
        self.walk_next()
    }

    /// When the first Cluster at the start of `b` begins.
    fn begins(&self, b: &[u8]) -> Option<u64> {
        let Index::Mkv(p) = &self.index else { return None };
        mkv::begins(b, p.tick, &self.desc.tracks)
    }

    /// The first Cluster was read as `b`, it is not read again.
    fn begins_in(&mut self, b: &[u8]) {
        (self.start, self.begin) = (self.begins(b).unwrap_or(0), None);
    }

    fn begin_done(&mut self) -> Result<Option<Need>, OpenError> {
        self.key.truncate(self.got);
        let key = take(&mut self.key);
        self.begins_in(&key);
        self.key_next()
    }

    /// The read of the first Cluster's Timestamp where no read before held it.
    fn begin_next(&mut self) -> Result<Option<Need>, OpenError> {
        let Some(at) = self.begin else { return self.key_next() };
        let len = (self.begin_end.min(self.len) - at).min(BEGIN_READ as u64) as usize;
        self.key.clear();
        self.key.resize(len, 0);
        self.stage = Stage::Begin;
        Ok(Some(Need { at, len }))
    }

    fn mp4(&mut self, head: Arc<[u8]>) -> Result<Option<Need>, OpenError> {
        if head.len() as u64 > self.caps.max_head {
            return Err(OpenError::TooLarge);
        }
        self.head = match profluens_containers::mp4::plain_head(&head).map_err(OpenError::mp4)? {
            Some(plain) => Arc::from(plain),
            None => head,
        };
        if profluens_containers::mp4::frag::length_stated(&self.head) == Some(false) {
            let sidx_at = profluens_containers::mp4::frag::sidx_chain(&self.head);
            // the fragments are the index's, the length alone needs the last one
            let tail = TailAt::new(self.len, sidx_at);
            let tail = if self.want.index {
                tail.keyed(profluens_containers::mp4::Tables::keyed_track(&self.head))
            } else {
                tail.with_sidx_tracks(profluens_containers::mp4::frag::sidx_tracks(&self.head))
                    .with_movie_tracks(profluens_containers::mp4::frag::movie_tracks(&self.head))
                    .length_only()
            };
            self.stage = Stage::Mp4Tail(Box::new(tail));
            return Ok(None);
        }
        self.mp4_described(&Tail::default())
    }

    /// The sparse head described, or the whole head read where the walk gave none or the
    /// tracks of its head do not parse.
    fn mp4_sparse(&mut self, sparse: Sparse) -> Result<Option<Need>, OpenError> {
        if let Sparse::Head(head) = sparse
            && let Ok(next) = self.mp4(Arc::from(head))
        {
            return Ok(next);
        }
        self.desc = Desc::default();
        self.keys.clear();
        self.stage = Stage::Mp4Head(Mp4HeadOwned::new(take(&mut self.window), self.len));
        Ok(None)
    }

    fn mp4_described(&mut self, tail: &Tail) -> Result<Option<Need>, OpenError> {
        let head = Arc::clone(&self.head);
        (self.duration, self.index) =
            mp4::describe(&head, self.len, self.want, tail, &mut self.desc, &mut self.keys)?;
        if let Index::Mp4(tables) = &self.index {
            self.start = tables.begins_ns(&head).unwrap_or(0);
        }
        // read in file order
        self.keys.sort_unstable_by_key(|k| std::cmp::Reverse(k.at));
        if (self.want.meta || self.want.chapters)
            && let profluens_containers::mp4::MoovExtent::InPrefix { offset, len } =
                profluens_containers::mp4::locate_moov(&head, head.len() as u64)
        {
            let moov_span = offset..offset + len;
            if self.want.meta {
                self.meta = Meta::Moov(moov_span.clone());
            } else {
                self.chapters = Chapters::Moov(moov_span.clone());
            }
            // the titles are samples spread over the mdat, up to a read each
            let track = (head.get(moov_span).filter(|_| self.want.chapters))
                .and_then(profluens_containers::mp4::chapters::chapter_track);
            if let Some(track) = track.filter(|track| !track.samples.is_empty()) {
                self.stage = Stage::Chapters(Box::new(TextAt::new(track)));
                return Ok(None);
            }
        }
        self.key_next()
    }

    fn avi(&mut self, head: Arc<[u8]>) -> Result<Option<Need>, OpenError> {
        let (duration, movi) = avi::describe(&head, &mut self.desc)?;
        (self.duration, self.head, self.movi) = (duration, head, movi);
        // the codec head of a stream from the bytes held past movi, else one read of them
        if let Some(m) = movi
            && avi::wants_head(&self.desc)
            && !self.avi_heads()
        {
            let to = m.movi_data_start.saturating_add(avi::HEAD_WINDOW).min(self.len);
            if to > self.window.len() as u64 {
                if self.window.len() < self.head.len() {
                    self.window = self.head.to_vec();
                }
                return Ok(self.grow(to as usize));
            }
        }
        self.avi_tail()
    }

    /// The codec heads from the window past `movi`, whether the tracks are settled.
    fn avi_heads(&mut self) -> bool {
        let Some(m) = self.movi else { return true };
        let at = usize::try_from(m.movi_data_start).unwrap_or(usize::MAX);
        match self.window.get(at..) {
            Some(movi) if !movi.is_empty() => avi::head_from_movi(movi, &mut self.desc),
            _ => false,
        }
    }

    /// The idx1 read when wanted, else the open is done.
    fn avi_tail(&mut self) -> Result<Option<Need>, OpenError> {
        match self.movi.filter(|_| self.want.index) {
            Some(movi) => {
                let at = Idx1At::new(movi.movi_end, self.len).with_odml(&self.head);
                self.stage = Stage::Idx1(at);
                Ok(None)
            }
            None => self.done(),
        }
    }

    fn avi_index(&mut self, idx1: Option<Idx1Body>) -> Result<Option<Need>, OpenError> {
        let index = AviIndex::build(&self.head, idx1.as_ref(), Some(self.len));
        self.index = index.map_or(Index::None, |i| Index::Avi(Arc::new(i)));
        self.done()
    }

    /// The window grown while the first stream's comment, one that states speakers or a Vorbis
    /// header may follow, then the last page's granule.
    fn ogg_more(&mut self) -> Result<Option<Need>, OpenError> {
        let have = self.window.len() as u64;
        let Some(scan) = self.ogg.as_ref() else { return self.ogg_done() };
        let wants_heads = scan.wants_heads();
        let wants_comment = (self.want.meta || self.want.chapters) && scan.wants_comment()
            || scan.wants_layout(&self.desc);
        let extra = match wants_heads || self.want.meta {
            true => self.caps.max_tags.max(self.caps.max_picture),
            false => self.caps.max_tags,
        };
        let cap = (self.caps.window as u64).saturating_add(extra);
        if (wants_heads || wants_comment) && have > 0 && have < self.len && have < cap {
            let to = have.saturating_mul(2).min(self.len).min(cap);
            return Ok(self.grow(to as usize));
        }
        if self.len > have {
            let at =
                self.len.saturating_sub(profluens_containers::ogg::OGG_TAIL_LEN as u64).max(have);
            return Ok(self.read_tail(at));
        }
        self.ogg_done()
    }

    fn ogg_done(&mut self) -> Result<Option<Need>, OpenError> {
        let scan = self.ogg.take().ok_or(OpenError::NoStreams)?;
        let tail = match self.tail.is_empty() {
            true => {
                let n = self.window.len().min(profluens_containers::ogg::OGG_TAIL_LEN);
                &self.window[self.window.len() - n..]
            }
            false => &self.tail[..],
        };
        self.start = scan.begins_ns();
        let (duration, comment) = scan.finish(tail, self.len, &mut self.desc)?;
        self.duration = duration;
        if let Some(comment_span) = comment {
            if self.want.meta {
                self.meta = Meta::Ogg(comment_span);
            } else if self.want.chapters {
                self.chapters = Chapters::Ogg(comment_span);
            }
        }
        self.head = Arc::from(take(&mut self.window));
        self.done()
    }

    /// The window grown to the head the FLV demuxer starts from.
    fn flv_more(&mut self) -> Result<Option<Need>, OpenError> {
        let to = self.len.min(profluens_containers::flv::HEAD as u64) as usize;
        match self.window.len() < to {
            true => Ok(self.grow(to)),
            false => self.flv_done(),
        }
    }

    fn flv_done(&mut self) -> Result<Option<Need>, OpenError> {
        self.window.truncate(profluens_containers::flv::HEAD);
        (self.duration, self.start) = flv::describe(&self.window, &mut self.desc)?;
        self.head = Arc::from(take(&mut self.window));
        self.done()
    }

    /// The window grown while the program map or a stream's head is still to come, then the
    /// tail for the last stamps.
    fn ts_more(&mut self) -> Result<Option<Need>, OpenError> {
        let have = self.window.len();
        let wants = self.ts.as_ref().is_some_and(|s| s.wants());
        if wants && (have as u64) < self.len && have < ts::HEAD_MAX {
            let to = have.saturating_mul(2).clamp(64 << 10, ts::HEAD_MAX);
            return Ok(self.grow(usize::try_from(self.len).map_or(to, |l| to.min(l))));
        }
        match self.len > have as u64 {
            true => Ok(self.read_tail(self.len.saturating_sub(ts::TAIL).max(have as u64))),
            false => self.ts_done(),
        }
    }

    fn ts_done(&mut self) -> Result<Option<Need>, OpenError> {
        let mut scan = self.ts.take().ok_or(OpenError::NoStreams)?;
        scan.settle(&self.window);
        if !self.tail.is_empty() {
            scan.tail(self.tail_at, &self.tail);
        }
        self.duration = scan.finish(&mut self.desc, self.want.hdr10plus)?;
        self.head = Arc::from(take(&mut self.window));
        self.done()
    }

    /// The window grown to the head `psdemux` starts from.
    fn ps_more(&mut self) -> Result<Option<Need>, OpenError> {
        let to = usize::try_from(self.len).map_or(ps::HEAD, |l| l.min(ps::HEAD));
        match self.window.len() < to {
            true => Ok(self.grow(to)),
            false => self.ps_tail(),
        }
    }

    fn ps_tail(&mut self) -> Result<Option<Need>, OpenError> {
        let have = self.window.len() as u64;
        match self.len > have {
            true => Ok(self.read_tail(
                self.len.saturating_sub(profluens_containers::ps::TAIL_LEN as u64).max(have),
            )),
            false => self.ps_done(),
        }
    }

    fn ps_done(&mut self) -> Result<Option<Need>, OpenError> {
        let tail = match self.tail.is_empty() {
            true => {
                &self.window[self.window.len().saturating_sub(profluens_containers::ps::TAIL_LEN)..]
            }
            false => &self.tail[..],
        };
        self.duration = ps::describe(&self.window, tail, &mut self.desc)?;
        self.head = Arc::from(take(&mut self.window));
        self.done()
    }

    /// The track, then a WAV file's chunks behind its data when its INFO is not in the head.
    fn bare(&mut self, h: BareHead, raw: RawTags) -> Result<Option<Need>, OpenError> {
        bare::describe(&h, &raw, &mut self.desc);
        self.duration = h.duration_ns.max(0) as u64;
        self.index = Index::Bare(Arc::new(h));
        if !self.want.meta {
            if self.want.chapters && self.kind == Kind::Flac {
                let blocks: Vec<Vec<u8>> = raw.comment_blocks().map(<[u8]>::to_vec).collect();
                if !blocks.is_empty() {
                    self.chapters = Chapters::Flac(blocks);
                }
            }
            return self.done();
        }
        let (mut info, mut past) = (Span::default(), None);
        if self.kind == Kind::Wav {
            match wav::info(&raw.head, 0, self.len) {
                wav::Info::At(r) => info = self.desc.put(&raw.head[r]),
                wav::Info::Past(at) => past = Some(at),
                wav::Info::None => {}
            }
        }
        self.meta = Meta::Bare { raw, flac: self.kind == Kind::Flac, info };
        // a chunk header and the form at least
        match past.map(|at| (at, (self.len - at).min(self.caps.max_tags))).filter(|p| p.1 >= 12) {
            Some((at, n)) => Ok(self.read_tail_n(at, n as usize)),
            None => self.done(),
        }
    }

    fn wav_done(&mut self) -> Result<Option<Need>, OpenError> {
        if let wav::Info::At(r) = wav::info(&self.tail, self.tail_at, self.len)
            && let Meta::Bare { info, .. } = &mut self.meta
        {
            *info = self.desc.put(&self.tail[r]);
        }
        self.done()
    }

    /// The next first key unit scanned from the bytes held, else the read of what is not held,
    /// then the open is done.
    fn key_next(&mut self) -> Result<Option<Need>, OpenError> {
        while let Some(&k) = self.keys.last() {
            let (mut tracks, mut key) = (take(&mut self.desc.tracks), take(&mut self.key));
            let (b, eof) = self.held_from(k.at).unwrap_or((&[], false));
            let b = &b[..b.len().min(k.len)];
            let whole = eof || b.len() == k.len;
            let settled = scan_key(self.kind, k, b, whole, &mut tracks);
            let pre = b.len();
            if !settled {
                key.clear();
                key.extend_from_slice(b);
                key.resize(k.len, 0);
            }
            (self.desc.tracks, self.key) = (tracks, key);
            if settled {
                self.keys.pop();
                continue;
            }
            self.stage = Stage::Key { pre };
            return Ok(Some(Need { at: k.at + pre as u64, len: k.len - pre }));
        }
        self.done()
    }

    /// Steps the Matroska walk over held bytes while they reach, else reads what it wants next.
    fn walk_next(&mut self) -> Result<Option<Need>, OpenError> {
        let Index::Mkv(p) = &self.index else { return self.key_next() };
        let p = Arc::clone(p);
        if self.begin.is_some_and(|at| at == self.key_at) && !self.key.is_empty() {
            let key = take(&mut self.key);
            self.begins_in(&key);
            self.key = key;
        }
        let mut tracks = take(&mut self.desc.tracks);
        let mut need = None;
        while let Some(mut w) = self.walk.take() {
            let Some((at, len)) = w.want() else {
                w.finish(&mut tracks);
                break;
            };
            let held = self.held_from(at).unwrap_or((&[], false));
            let read = at.checked_sub(self.key_at).and_then(|off| usize::try_from(off).ok());
            let read = read.and_then(|off| self.key.get(off..));
            let end = self.key_short || self.key_at + self.key.len() as u64 >= self.len;
            let read = read.map(|b| (b, end));
            let (b, eof) = read.filter(|r| r.0.len() > held.0.len()).unwrap_or(held);
            if !w.enough(b, eof) {
                w.read();
                self.walk = Some(w);
                need = Some(Need { at, len });
                break;
            }
            w.step(&b[..b.len().min(len)], &p, &mut tracks);
            self.walk = Some(w);
        }
        self.desc.tracks = tracks;
        let Some(n) = need else {
            (self.walk, self.key) = (None, Vec::new());
            return self.begin_next();
        };
        self.key.clear();
        self.key.resize(n.len, 0);
        (self.key_at, self.stage) = (n.at, Stage::Key { pre: 0 });
        Ok(Some(n))
    }

    /// The key unit read, short at the end of the file or of what the reader gave.
    fn key_read(&mut self) -> Result<Option<Need>, OpenError> {
        if self.walk.is_some() {
            return self.walk_next();
        }
        if let Some(k) = self.keys.pop() {
            let mut tracks = take(&mut self.desc.tracks);
            scan_key(self.kind, k, &self.key, true, &mut tracks);
            self.desc.tracks = tracks;
        }
        self.key = Vec::new();
        self.key_next()
    }

    /// Answers `need` from the window, the head or the tail when they hold it, for the inner
    /// machines.
    fn serve(&mut self, need: Need) -> bool {
        let OpenAt { stage, window, head, head_prefix, tail, tail_at, len, .. } = self;
        let buf = match stage {
            Stage::MkvHead(m) => m.buf(),
            Stage::Cues(m) => m.buf(),
            Stage::Meta(m) => m.buf(),
            Stage::Chapters(m) => m.buf(),
            Stage::Mp4Tail(m) => m.buf(),
            Stage::Idx1(m) => m.buf(),
            _ => return false,
        };
        let end = need.at.saturating_add(need.len as u64);
        let held = |at: u64, b: &[u8]| {
            let b_end = at + b.len() as u64;
            let fits = need.at >= at && need.at <= b_end && (end <= b_end || b_end == *len);
            fits.then(|| (need.at - at) as usize..(end.min(b_end) - at) as usize)
        };
        let front =
            if window.len() >= head.len() || !*head_prefix { &window[..] } else { &head[..] };
        let (src, range) = match (held(0, front), held(*tail_at, &tail[..])) {
            (Some(r), _) => (front, r),
            (None, Some(r)) if !tail.is_empty() => (&tail[..], r),
            _ => return false,
        };
        let n = range.len();
        buf[..n].copy_from_slice(&src[range]);
        match stage {
            Stage::MkvHead(m) => m.filled(n),
            Stage::Cues(m) => m.filled(n),
            Stage::Meta(m) => m.filled(n),
            Stage::Chapters(m) => m.filled(n),
            Stage::Mp4Tail(m) => m.filled(n),
            Stage::Idx1(m) => m.filled(n),
            _ => {}
        }
        true
    }

    fn opened(&mut self) -> Opened {
        let d = take(&mut self.desc);
        Opened {
            kind: self.kind,
            len: self.len,
            duration_ns: self.duration,
            start_ns: self.start,
            head: std::mem::replace(&mut self.head, Arc::from(&[][..])),
            tracks: d.tracks,
            arena: d.arena,
            index: crate::Index(take(&mut self.index)),
            meta: crate::Meta(take(&mut self.meta)),
            chapters: crate::Chapters(take(&mut self.chapters)),
            chapter_track: take(&mut self.chapter_track),
            skipped: d.skipped,
        }
    }
}

/// [`crate::TrackDesc::hdr10plus`] of the MP4 track `k` names from `b`, its bytes from its
/// start. Whether it is settled, a unit cut short settles on its lead when `whole`.
fn scan_key(kind: Kind, k: Key, b: &[u8], whole: bool, tracks: &mut [crate::TrackDesc]) -> bool {
    if kind != Kind::Mp4 {
        return true;
    }
    if whole && let Some(t) = tracks.get_mut(k.track) {
        t.hdr10plus = plus::stream(t.family, t.nal_length, b);
    }
    whole
}

impl Fetch for OpenAt {
    type Out = Opened;
    type Err = OpenError;

    fn poll(&mut self) -> Result<Step<Opened>, OpenError> {
        loop {
            match self.step() {
                Err(e) => {
                    self.stage = Stage::Done;
                    return Err(e);
                }
                // past the end, a short read found it or the length stated it
                Ok(Some(need)) if need.at >= self.len => self.filled(0),
                Ok(Some(need)) if self.serve(need) => {}
                Ok(Some(need)) => return Ok(Step::Need(need)),
                Ok(None) => return Ok(Step::Done(self.opened())),
            }
        }
    }

    fn buf(&mut self) -> &mut [u8] {
        match &mut self.stage {
            Stage::Window => &mut self.window,
            Stage::Grow { from } => {
                let from = *from;
                &mut self.window[from..]
            }
            Stage::Tail => &mut self.tail,
            Stage::MkvHead(m) => m.buf(),
            Stage::Cues(m) => m.buf(),
            Stage::Meta(m) => m.buf(),
            Stage::Mp4Head(m) => m.buf(),
            Stage::Mp4Sparse(m) => m.buf(),
            Stage::Mp4Tail(m) => m.buf(),
            Stage::Chapters(m) => m.buf(),
            Stage::AviHead(m) => m.buf(),
            Stage::Idx1(m) => m.buf(),
            Stage::Bare(m) => m.buf(),
            Stage::Key { pre } => {
                let pre = *pre;
                &mut self.key[pre..]
            }
            Stage::Begin => &mut self.key,
            Stage::Start | Stage::Done => &mut [],
        }
    }

    fn filled(&mut self, n: usize) {
        match &mut self.stage {
            Stage::MkvHead(m) => m.filled(n),
            Stage::Cues(m) => m.filled(n),
            Stage::Meta(m) => m.filled(n),
            Stage::Mp4Head(m) => m.filled(n),
            Stage::Mp4Sparse(m) => m.filled(n),
            Stage::Mp4Tail(m) => m.filled(n),
            Stage::Chapters(m) => m.filled(n),
            Stage::AviHead(m) => m.filled(n),
            Stage::Idx1(m) => m.filled(n),
            Stage::Bare(m) => m.filled(n),
            _ => self.got = n.min(self.buf().len()),
        }
    }
}
