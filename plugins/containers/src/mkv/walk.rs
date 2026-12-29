use std::convert::Infallible;
use std::fmt;

use profluens_core::fetch::{Fetch, Need, Step};

use crate::mkv::ebml::{self, id};
use crate::mkv::extras::{Attachment, MAX_ATTACHMENTS};
use crate::mkv::reader::{ELEMENT_HEAD, read_uint};
use crate::mkv::tags::{index_segment, is_cover_name};

/// A Chapters element past this is left out, room for [`crate::mkv::extras::MAX_CHAPTERS`] atoms.
pub const MAX_CHAPTERS_LEN: u64 = 1 << 20;
/// An attachment's name, media type or description past this is read as empty.
const MAX_LABEL: u64 = 1 << 10;
/// Children of an AttachedFile whose heads are read, each a read of its own. It has five.
const MAX_FIELDS: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WalkError {
    /// No element header where one must be, or a size or value that cannot be.
    Malformed { at: u64 },
}

impl fmt::Display for WalkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WalkError::Malformed { at } => write!(f, "no element header at byte {at}"),
        }
    }
}

impl std::error::Error for WalkError {}

/// An element's head at a file offset, where its data starts and ends.
#[derive(Clone, Copy, Debug)]
struct Head {
    id: [u8; 8],
    id_len: usize,
    data: u64,
    end: Option<u64>,
}

impl Head {
    fn is(&self, want: &[u8]) -> bool {
        self.id.get(..self.id_len) == Some(want)
    }
}

/// The head in `b`, read at `at`. None at the end of the file or for bytes that hold none.
fn head_in(b: &[u8], at: u64) -> Result<Option<Head>, WalkError> {
    let Ok(h) = ebml::read_element_header(b, 0) else { return Ok(None) };
    let mut id = [0u8; 8];
    let id_len = h.id.len().min(8);
    id[..id_len].copy_from_slice(&h.id[..id_len]);
    let data = at.checked_add(h.data_start as u64).ok_or(WalkError::Malformed { at })?;
    let end = match h.size {
        Some(s) => Some(data.checked_add(s).ok_or(WalkError::Malformed { at })?),
        None => None,
    };
    Ok(Some(Head { id, id_len, data, end }))
}

/// A file's Tags, Chapters and image attachments as [`MetaAt`] reads them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Meta {
    /// The Tags element with its head, empty without one or past the cap.
    pub tags: Vec<u8>,
    /// Images of the Attachments, covers first then in file order.
    pub pictures: Vec<Attachment>,
    /// What stopped the walk, the first error. What was read before it is kept.
    pub error: Option<WalkError>,
    /// The Chapters element with its head, empty without one, past [`MAX_CHAPTERS_LEN`] or
    /// malformed. A bad Chapters is no error, the Tags are read all the same.
    pub chapters: Vec<u8>,
}

/// An AttachedFile's fields by where [`MetaAt`] keeps their spans, in the order it reads them.
const MIME: usize = 0;
const UID: usize = 1;
const NAME: usize = 2;
const DESC: usize = 3;
const DATA: usize = 4;

/// The read in flight of [`MetaAt`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MetaState {
    Start,
    /// The Chapters element's head at `at`.
    ChapHead {
        at: u64,
    },
    /// The Chapters whole.
    Chapters,
    /// The Tags element's head at `at`.
    TagsHead {
        at: u64,
    },
    /// The Tags whole.
    Tags,
    /// The Attachments element's head at `at`.
    AttHead {
        at: u64,
    },
    /// An AttachedFile's head at `at`.
    File {
        at: u64,
    },
    /// A child head of the AttachedFile at `at`.
    Field {
        at: u64,
    },
    /// An image's field, [`MIME`] to [`DATA`].
    Pic {
        field: usize,
    },
}

/// The Chapters, Tags and image attachments the SeekHead of a head names. Tags in the head need
/// no read, past it one, and Tags past `max_tags` bytes are left out, Chapters likewise past
/// [`MAX_CHAPTERS_LEN`]. The Attachments are walked by their elements' heads, an attachment's
/// media type is read first and an image's other fields and data of `max_picture` bytes or less
/// after it, fonts stay unread. Images past `max_picture_total` bytes in all are left out, a cover
/// taking the room of those that are none, and the image data read, the dropped too, stays
/// within twice `max_picture_total`. The walk ends past [`MAX_ATTACHMENTS`] attached files, an
/// attached file past its first children.
/// Whatever the head holds is taken from it unread. An error in the Tags still walks the
/// Attachments, one in the Attachments keeps the images before it.
#[derive(Debug)]
pub struct MetaAt<'h> {
    head: &'h [u8],
    walk: MetaWalk,
}

impl<'h> MetaAt<'h> {
    pub fn new(head: &'h [u8], max_tags: u64, max_picture: u64, max_picture_total: u64) -> Self {
        MetaAt { head, walk: MetaWalk::new(head, max_tags, max_picture, max_picture_total) }
    }
}

impl Fetch for MetaAt<'_> {
    type Out = Meta;
    type Err = Infallible;

    fn poll(&mut self) -> Result<Step<Meta>, Infallible> {
        Ok(self.walk.poll(self.head))
    }

    fn buf(&mut self) -> &mut [u8] {
        self.walk.buf()
    }

    fn filled(&mut self, n: usize) {
        self.walk.filled(n);
    }
}

/// [`MetaAt`] owning its head, a `Vec<u8>` or an `Arc<[u8]>` shared with the demuxer, to sit
/// inside a machine that owns its bytes.
#[derive(Debug)]
pub struct MetaOwned<H> {
    head: H,
    walk: MetaWalk,
}

impl<H: AsRef<[u8]>> MetaOwned<H> {
    pub fn new(head: H, max_tags: u64, max_picture: u64, max_picture_total: u64) -> Self {
        let walk = MetaWalk::new(head.as_ref(), max_tags, max_picture, max_picture_total);
        MetaOwned { head, walk }
    }

    pub fn into_head(self) -> H {
        self.head
    }

    /// The Tags and the Attachments at `tags` and `attachments` where the head names neither,
    /// a head cut before them whose SeekHead leaves them out.
    pub fn with_places(mut self, tags: Option<u64>, attachments: Option<u64>) -> Self {
        if let Some(p) = &mut self.walk.index {
            (p.tags, p.attachments) = (p.tags.or(tags), p.attachments.or(attachments));
        }
        self
    }

    /// The Chapters at `chapters` where the head names none, as [`MetaOwned::with_places`].
    pub fn with_chapters(mut self, chapters: Option<u64>) -> Self {
        if let Some(p) = &mut self.walk.index {
            p.chapters = p.chapters.or(chapters);
        }
        self
    }
}

impl<H: AsRef<[u8]>> Fetch for MetaOwned<H> {
    type Out = Meta;
    type Err = Infallible;

    fn poll(&mut self) -> Result<Step<Meta>, Infallible> {
        Ok(self.walk.poll(self.head.as_ref()))
    }

    fn buf(&mut self) -> &mut [u8] {
        self.walk.buf()
    }

    fn filled(&mut self, n: usize) {
        self.walk.filled(n);
    }
}

/// Where the walk finds each master, absolute.
#[derive(Clone, Copy, Debug)]
struct Places {
    tags: Option<u64>,
    attachments: Option<u64>,
    chapters: Option<u64>,
}

/// The walk of [`MetaAt`] and [`MetaOwned`], the head handed in at each poll.
#[derive(Debug)]
struct MetaWalk {
    /// The SeekHead's masters, None for a head with no Segment.
    index: Option<Places>,
    max_tags: u64,
    max_picture: u64,
    max_picture_total: u64,
    /// Bytes of the images kept.
    held: u64,
    /// Bytes of the images read, the dropped ones too.
    read: u64,
    /// Heads of the Attachments' children read.
    files: usize,
    /// Heads of the AttachedFile's children read.
    fields: usize,
    state: MetaState,
    hd: [u8; ELEMENT_HEAD],
    /// The Chapters, the Tags, a label or an image's data, read whole.
    whole: Vec<u8>,
    /// Bytes of the read in flight, in `hd` or `whole`.
    len: usize,
    got: usize,
    meta: Meta,
    att_end: u64,
    file_end: u64,
    covers: usize,
    /// The spans of the AttachedFile's fields by [`MIME`] to [`DATA`].
    spans: [Option<(u64, u64)>; 5],
    pic: Attachment,
}

/// Keeps `b` as the image's `field`, a label or the UID.
fn keep(pic: &mut Attachment, field: usize, b: &[u8]) {
    match field {
        MIME => pic.media_type = ebml::read_text(b),
        UID => pic.uid = read_uint(b),
        NAME => pic.name = ebml::read_text(b),
        _ => pic.description = ebml::read_text(b),
    }
}

impl MetaWalk {
    // Empty until the Tags or a field is read whole, cold, once per item.
    #[allow(clippy::disallowed_methods)]
    fn new(head: &[u8], max_tags: u64, max_picture: u64, max_picture_total: u64) -> Self {
        MetaWalk {
            index: index_segment(head).map(|ix| Places {
                tags: ix.tags,
                attachments: ix.attachments,
                chapters: ix.chapters,
            }),
            max_tags,
            max_picture,
            max_picture_total,
            held: 0,
            read: 0,
            files: 0,
            fields: 0,
            state: MetaState::Start,
            hd: [0; ELEMENT_HEAD],
            whole: Vec::new(),
            len: 0,
            got: 0,
            meta: Meta::default(),
            att_end: 0,
            file_end: 0,
            covers: 0,
            spans: [None; 5],
            pic: Attachment::default(),
        }
    }

    /// `len` bytes at `at` into `hd`, read in `state`.
    fn small_at(&mut self, state: MetaState, at: u64, len: usize) -> Option<Need> {
        (self.state, self.len) = (state, len);
        Some(Need { at, len })
    }

    /// `len` bytes at `at` into `whole`, read in `state`.
    fn whole_at(&mut self, state: MetaState, at: u64, len: usize) -> Option<Need> {
        self.whole.clear();
        self.whole.resize(len, 0);
        (self.state, self.len) = (state, len);
        Some(Need { at, len })
    }

    /// The bytes read into `whole`, without the room an earlier read or a file that ends early
    /// left unused.
    fn read_whole(&mut self) -> Vec<u8> {
        self.whole.truncate(self.got);
        self.whole.shrink_to_fit();
        std::mem::take(&mut self.whole)
    }

    /// The element whose head was read at `at`.
    fn element(&self, at: u64) -> Result<Head, WalkError> {
        head_in(&self.hd[..self.got], at)?.ok_or(WalkError::Malformed { at })
    }

    /// The Tags once the Chapters are done, else the Attachments.
    fn tags(&mut self) -> Option<Need> {
        if self.max_tags == 0 {
            return self.attachments();
        }
        match self.index?.tags {
            Some(at) => self.small_at(MetaState::TagsHead { at }, at, ELEMENT_HEAD),
            None => self.attachments(),
        }
    }

    /// The Attachments once the Tags are done, None when the walk is.
    fn attachments(&mut self) -> Option<Need> {
        if self.max_picture == 0 {
            return None;
        }
        let at = self.index?.attachments?;
        self.small_at(MetaState::AttHead { at }, at, ELEMENT_HEAD)
    }

    /// The AttachedFile at `at`, None past the Attachments.
    fn file(&mut self, at: u64) -> Option<Need> {
        if at >= self.att_end || self.files == MAX_ATTACHMENTS {
            return None;
        }
        self.files += 1;
        self.small_at(MetaState::File { at }, at, ELEMENT_HEAD)
    }

    /// The AttachedFile's child at `at`, its fields once past them.
    fn field(&mut self, at: u64) -> Result<Option<Need>, WalkError> {
        if at < self.file_end && self.fields < MAX_FIELDS {
            self.fields += 1;
            return Ok(self.small_at(MetaState::Field { at }, at, ELEMENT_HEAD));
        }
        self.pic_from(MIME)
    }

    /// The image's fields from `field` on. Once the media type is read, an AttachedFile that is
    /// no image of `max_picture` bytes or less is left for the next, and once its name is read
    /// one that has no room.
    fn pic_from(&mut self, field: usize) -> Result<Option<Need>, WalkError> {
        for f in field..=DATA {
            if f == UID {
                let is_image = self.pic.media_type.get(..6);
                let is_image = is_image.is_some_and(|p| p.eq_ignore_ascii_case("image/"));
                let max = self.max_picture;
                let fits = |&(f, t): &(u64, u64)| is_image && t > f && t - f <= max;
                let Some((from, to)) = self.spans[DATA].filter(fits) else {
                    return Ok(self.file(self.file_end));
                };
                usize::try_from(to - from).map_err(|_| WalkError::Malformed { at: from })?;
            }
            if f == DATA && !self.room_for(self.spans[DATA].map_or(0, |(from, to)| to - from)) {
                return Ok(self.file(self.file_end));
            }
            let span = match f {
                UID => self.spans[UID].filter(|&(u, e)| e - u <= 8),
                DATA => self.spans[DATA],
                _ => self.spans[f].filter(|&(from, to)| to - from <= MAX_LABEL),
            };
            let Some((from, to)) = span.filter(|&(from, to)| to > from) else {
                keep(&mut self.pic, f, &[]);
                continue;
            };
            let (state, len) = (MetaState::Pic { field: f }, (to - from) as usize);
            return Ok(match f {
                UID => self.small_at(state, from, len),
                _ => self.whole_at(state, from, len),
            });
        }
        let a = std::mem::take(&mut self.pic);
        self.held += a.data.len() as u64;
        if is_cover_name(&a.name) {
            self.meta.pictures.insert(self.covers, a);
            self.covers += 1;
        } else {
            self.meta.pictures.push(a);
        }
        Ok(self.file(self.file_end))
    }

    /// An image of `len` bytes fits in `max_picture_total` with those kept. A cover that fits with
    /// the covers kept drops the last images that are none until it does. No image is read once the
    /// images read, the dropped ones too, would pass twice `max_picture_total`.
    fn room_for(&mut self, len: u64) -> bool {
        let read = self.read.saturating_add(len);
        if read > self.max_picture_total.saturating_mul(2) {
            return false;
        }
        let fits = |held: u64| held.saturating_add(len) <= self.max_picture_total;
        if !fits(self.held) && is_cover_name(&self.pic.name) {
            let covers = &self.meta.pictures[..self.covers];
            if fits(covers.iter().map(|cover| cover.data.len() as u64).sum()) {
                while !fits(self.held)
                    && let Some(dropped) = self.meta.pictures.pop()
                {
                    self.held -= dropped.data.len() as u64;
                }
            }
        }
        let room = fits(self.held);
        if room {
            self.read = read;
        }
        room
    }

    /// What the read in flight gives, and the next read. None when the walk is done.
    // Cold path, once per item.
    #[allow(clippy::disallowed_methods)]
    fn step(&mut self, head: &[u8]) -> Result<Option<Need>, WalkError> {
        match self.state {
            MetaState::Start => {
                (self.meta, self.covers, self.held, self.files) = (Meta::default(), 0, 0, 0);
                self.read = 0;
                match self.index.and_then(|p| p.chapters) {
                    Some(at) => Ok(self.small_at(MetaState::ChapHead { at }, at, ELEMENT_HEAD)),
                    None => Ok(self.tags()),
                }
            }
            MetaState::ChapHead { at } => {
                let Ok(el) = self.element(at) else { return Ok(self.tags()) };
                let len = el.end.map(|end| end - at);
                let len = len.filter(|&len| len <= MAX_CHAPTERS_LEN && el.is(id::CHAPTERS));
                let Some(len) = len.and_then(|len| usize::try_from(len).ok()) else {
                    return Ok(self.tags());
                };
                let from = usize::try_from(at).ok();
                match from.and_then(|from| head.get(from..from.checked_add(len)?)) {
                    Some(b) => {
                        self.meta.chapters = b.to_vec();
                        Ok(self.tags())
                    }
                    None => Ok(self.whole_at(MetaState::Chapters, at, len)),
                }
            }
            MetaState::Chapters => {
                self.meta.chapters = self.read_whole();
                Ok(self.tags())
            }
            MetaState::TagsHead { at } => {
                let el = self.element(at)?;
                let len = el.end.map(|end| end - at);
                let len = len.filter(|&len| len <= self.max_tags && el.is(id::TAGS));
                let Some(len) = len.and_then(|len| usize::try_from(len).ok()) else {
                    return Ok(self.attachments());
                };
                let from = usize::try_from(at).ok();
                match from.and_then(|from| head.get(from..from.checked_add(len)?)) {
                    Some(b) => {
                        self.meta.tags = b.to_vec();
                        Ok(self.attachments())
                    }
                    None => Ok(self.whole_at(MetaState::Tags, at, len)),
                }
            }
            MetaState::Tags => {
                self.meta.tags = self.read_whole();
                Ok(self.attachments())
            }
            MetaState::AttHead { at } => {
                let top = self.element(at)?;
                let Some(end) = top.end.filter(|_| top.is(id::ATTACHMENTS)) else {
                    return Ok(None);
                };
                self.att_end = end;
                Ok(self.file(top.data))
            }
            MetaState::File { at } => {
                let file = self.element(at)?;
                let Some(fe) = file.end else { return Ok(None) };
                self.file_end = fe;
                if !file.is(id::ATTACHED_FILE) {
                    return Ok(self.file(fe));
                }
                (self.spans, self.pic, self.fields) = ([None; 5], Attachment::default(), 0);
                self.field(file.data)
            }
            MetaState::Field { at } => {
                let child = self.element(at)?;
                let Some(ge) = child.end else { return self.pic_from(MIME) };
                let ids = [id::FILE_MEDIA_TYPE, id::FILE_UID, id::FILE_NAME, id::FILE_DESCRIPTION];
                let slot = ids.iter().position(|want| child.is(want));
                if let Some(slot) = slot.or(child.is(id::FILE_DATA).then_some(DATA)) {
                    self.spans[slot] = Some((child.data, ge));
                }
                self.field(ge)
            }
            MetaState::Pic { field: DATA } => {
                self.pic.data = self.read_whole();
                self.pic_from(DATA + 1)
            }
            MetaState::Pic { field } => {
                let b = match field {
                    UID => &self.hd[..self.got],
                    _ => &self.whole[..self.got],
                };
                keep(&mut self.pic, field, b);
                self.pic_from(field + 1)
            }
        }
    }
}

impl MetaWalk {
    fn poll(&mut self, head: &[u8]) -> Step<Meta> {
        loop {
            let tags = matches!(self.state, MetaState::TagsHead { .. } | MetaState::Tags);
            let next = match self.step(head) {
                Ok(next) => next,
                Err(e) if tags => {
                    // an error in the Tags still walks the Attachments
                    self.meta.error = Some(e);
                    self.attachments()
                }
                Err(e) => {
                    self.meta.error.get_or_insert(e);
                    None
                }
            };
            match next {
                Some(need) if self.held(head, need) => {}
                Some(need) => return Step::Need(need),
                None => {
                    self.state = MetaState::Start;
                    return Step::Done(std::mem::take(&mut self.meta));
                }
            }
        }
    }

    /// Answers `need` from the head when it holds it. An element head cut at the head's end is
    /// taken when what is there parses.
    fn held(&mut self, head: &[u8], need: Need) -> bool {
        let from = usize::try_from(need.at).ok();
        let Some(have) = from.and_then(|at| head.get(at..)).filter(|h| !h.is_empty()) else {
            return false;
        };
        let n = have.len().min(need.len);
        let heads = matches!(
            self.state,
            MetaState::TagsHead { .. }
                | MetaState::ChapHead { .. }
                | MetaState::AttHead { .. }
                | MetaState::File { .. }
                | MetaState::Field { .. }
        );
        if n < need.len && !(heads && matches!(head_in(&have[..n], need.at), Ok(Some(_)))) {
            return false;
        }
        self.buf()[..n].copy_from_slice(&have[..n]);
        self.filled(n);
        true
    }

    fn buf(&mut self) -> &mut [u8] {
        match self.state {
            MetaState::Chapters
            | MetaState::Tags
            | MetaState::Pic { field: MIME | NAME | DESC | DATA } => &mut self.whole,
            _ => &mut self.hd[..self.len.min(ELEMENT_HEAD)],
        }
    }

    fn filled(&mut self, n: usize) {
        self.got = n.min(self.buf().len());
    }
}

#[cfg(test)]
// Test fixtures allocate freely.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use profluens_core::fetch::{drive_slice, drive_slice_log};

    fn el(out: &mut Vec<u8>, id: &[u8], body: &[u8]) {
        ebml::write_id(out, id);
        ebml::write_size(out, body.len() as u64);
        out.extend_from_slice(body);
    }

    fn master(id: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        el(&mut out, id, &children.concat());
        out
    }

    fn leaf(id: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        el(&mut out, id, body);
        out
    }

    /// The first read `m` hands the caller.
    fn first_need<F: Fetch>(m: &mut F) -> Need {
        match m.poll() {
            Ok(Step::Need(need)) => need,
            _ => unreachable!("no read first"),
        }
    }

    fn block(track: u8, rel: i16) -> Vec<u8> {
        let mut b = vec![0x80 | track];
        b.extend_from_slice(&rel.to_be_bytes());
        b.extend_from_slice(&[0x80, 1, 2, 3]);
        b
    }

    fn cluster(ts: u8, body: &[u8]) -> Vec<u8> {
        let mut c = leaf(id::TIMESTAMP, &[ts]);
        c.extend_from_slice(body);
        leaf(id::CLUSTER, &c)
    }

    fn attached(name: &str, mime: &str, data: &[u8]) -> Vec<u8> {
        let mut uid = Vec::new();
        ebml::write_uint(&mut uid, id::FILE_UID, 0x1234);
        master(
            id::ATTACHED_FILE,
            &[
                leaf(id::FILE_NAME, name.as_bytes()),
                leaf(id::FILE_MEDIA_TYPE, mime.as_bytes()),
                leaf(id::FILE_DESCRIPTION, b"desc"),
                leaf(id::FILE_DATA, data),
                uid,
            ],
        )
    }

    /// A file with Tags and Attachments behind its Cluster, the SeekHead naming both, the head
    /// and where each lies.
    fn meta_file(attachments: &[u8]) -> (Vec<u8>, usize, u64, u64) {
        let tags = master(id::TAGS, &[master(id::TAG, &[leaf(id::SIMPLE_TAG, b"x")])]);
        let ebml_head = master(id::EBML, &[leaf(id::DOC_TYPE, b"matroska")]);
        // 8 octet positions keep the SeekHead's size whatever they hold
        let seek = |pos: u64, target: &[u8]| {
            master(
                id::SEEK,
                &[leaf(id::SEEK_ID, target), leaf(id::SEEK_POSITION, &pos.to_be_bytes())],
            )
        };
        let seek_head =
            |t: u64, a: u64| master(id::SEEK_HEAD, &[seek(t, id::TAGS), seek(a, id::ATTACHMENTS)]);
        let cluster = cluster(0, &leaf(id::SIMPLE_BLOCK, &block(1, 0)));
        let tags_pos = (seek_head(0, 0).len() + cluster.len()) as u64;
        let att_pos = tags_pos + tags.len() as u64;
        let body = [seek_head(tags_pos, att_pos), cluster, tags, attachments.to_vec()].concat();
        let mut file = ebml_head;
        ebml::write_id(&mut file, id::SEGMENT);
        ebml::write_size(&mut file, body.len() as u64);
        let data = file.len() as u64;
        let head = file.len() + seek_head(0, 0).len();
        file.extend_from_slice(&body);
        (file, head, data + tags_pos, data + att_pos)
    }

    #[test]
    fn the_tags_and_images_are_read_by_the_seek_head_fonts_left_unread() {
        let font = vec![9u8; 50_000];
        let att = master(
            id::ATTACHMENTS,
            &[
                attached("art.png", "image/png", &[1, 2]),
                attached("font.ttf", "font/ttf", &font),
                attached("big.jpg", "image/jpeg", &[3; 300]),
                attached("Cover.JPG", "IMAGE/jpeg", &[4, 5, 6]),
            ],
        );
        let (file, head, tags_at, _) = meta_file(&att);
        let mut log = Vec::new();
        let mut meta = MetaAt::new(&file[..head], 1 << 20, 100, 1 << 20);
        let m = drive_slice_log(&mut meta, &file, &mut log).unwrap();
        assert!(m.error.is_none(), "{:?}", m.error);
        let tags_end = tags_at as usize + m.tags.len();
        assert_eq!(m.tags, file[tags_at as usize..tags_end]);
        let got: Vec<_> = m.pictures.iter().map(|a| (a.name.as_str(), a.data.as_slice())).collect();
        assert_eq!(got, [("Cover.JPG", &[4, 5, 6][..]), ("art.png", &[1, 2][..])], "covers first");
        let a = &m.pictures[1];
        assert_eq!(
            (a.uid, a.media_type.as_str(), a.description.as_str()),
            (0x1234, "image/png", "desc")
        );
        assert!(log.iter().all(|n| n.len < 300), "no font or oversized data read");
        assert_eq!(drive_slice(&mut meta, &file).unwrap(), m, "a walk that is done starts over");
        let none = drive_slice(&mut MetaAt::new(&file[..head], 4, 100, 1 << 20), &file).unwrap();
        assert!(none.tags.is_empty() && none.error.is_none(), "Tags past the cap left out");
        log.clear();
        let plain = drive_slice_log(
            &mut MetaAt::new(b"not matroska", 1 << 20, 100, 1 << 20),
            &file,
            &mut log,
        );
        let plain = plain.unwrap();
        assert!(plain.tags.is_empty() && plain.pictures.is_empty() && plain.error.is_none());
        assert!(log.is_empty());
        // Tags the head holds need no read
        let held = drive_slice_log(&mut MetaAt::new(&file, 1 << 20, 100, 1 << 20), &file, &mut log);
        assert_eq!(held.unwrap().tags, m.tags);
        assert!(log.iter().all(|n| n.len <= ELEMENT_HEAD || n.at > tags_end as u64), "{log:?}");
    }

    #[test]
    fn what_the_head_holds_is_taken_unread() {
        let att = master(
            id::ATTACHMENTS,
            &[
                attached("cover.png", "image/png", &[1, 2]),
                attached("font.ttf", "font/ttf", &[9; 500]),
                attached("art.jpg", "image/jpeg", &[3, 4, 5]),
            ],
        );
        let (file, head, _, att_at) = meta_file(&att);
        let mut log = Vec::new();
        let want = drive_slice_log(
            &mut MetaAt::new(&file[..head], 1 << 20, 100, 1 << 20),
            &file,
            &mut log,
        );
        let want = want.unwrap();
        assert_eq!(want.pictures.len(), 2);
        // Tags 2, Attachments 1, a file's head 1 and its 5 fields' 5, its media type 1, an
        // image's other 4 fields 4
        assert_eq!(log.len(), 32, "{log:?}");
        for cut in [file.len(), att_at as usize + 40, att_at as usize + 3, att_at as usize] {
            log.clear();
            let got = drive_slice_log(
                &mut MetaAt::new(&file[..cut], 1 << 20, 100, 1 << 20),
                &file,
                &mut log,
            );
            assert_eq!(got.unwrap(), want, "a head of {cut}");
            let behind = |n: &Need| n.at + n.len as u64 > cut as u64;
            assert!(log.iter().all(behind), "{cut}, {log:?}");
        }
        assert!(log.len() < 32, "{log:?}");
        log.clear();
        let mut m = MetaOwned::new(file.clone(), 1 << 20, 100, 1 << 20);
        assert_eq!(drive_slice_log(&mut m, &file, &mut log).unwrap(), want);
        assert!(log.is_empty(), "a whole file as the head reads nothing, {log:?}");
        assert_eq!(m.into_head(), file);
        let shared: std::sync::Arc<[u8]> = file[..head].into();
        let mut m = MetaOwned::new(std::sync::Arc::clone(&shared), 1 << 20, 100, 1 << 20);
        assert_eq!(drive_slice(&mut m, &file).unwrap(), want);
        assert_eq!(drive_slice(&mut m, &file).unwrap(), want, "a walk that is done starts over");
    }

    #[test]
    fn a_malformed_attachment_keeps_what_came_before_it() {
        let mut body = attached("cover.png", "image/png", &[1]);
        body.extend_from_slice(&[0x00; 16]);
        body.extend(attached("later.png", "image/png", &[2]));
        let (file, head, tags_at, att_at) = meta_file(&leaf(id::ATTACHMENTS, &body));
        let m = drive_slice(&mut MetaAt::new(&file[..head], 1 << 20, 100, 1 << 20), &file).unwrap();
        let bad = att_at + 5 + attached("cover.png", "image/png", &[1]).len() as u64;
        assert!(matches!(m.error, Some(WalkError::Malformed { at }) if at == bad), "{:?}", m.error);
        assert!(!m.tags.is_empty(), "the Tags read before it");
        assert_eq!(m.pictures.len(), 1, "the image before it");
        let need = first_need(&mut MetaAt::new(&file[..head], 1 << 20, 100, 1 << 20));
        assert_eq!(need, Need { at: tags_at, len: ELEMENT_HEAD }, "the read is the caller's");
    }

    /// Chapters and Tags behind the Cluster, the SeekHead naming both, and where each lies.
    fn chapters_file(chapters: &[u8]) -> (Vec<u8>, usize, u64) {
        let tags = master(id::TAGS, &[master(id::TAG, &[leaf(id::SIMPLE_TAG, b"x")])]);
        let seek = |pos: u64, target: &[u8]| {
            master(
                id::SEEK,
                &[leaf(id::SEEK_ID, target), leaf(id::SEEK_POSITION, &pos.to_be_bytes())],
            )
        };
        let seek_head =
            |c: u64, t: u64| master(id::SEEK_HEAD, &[seek(c, id::CHAPTERS), seek(t, id::TAGS)]);
        let cluster = cluster(0, &leaf(id::SIMPLE_BLOCK, &block(1, 0)));
        let chap_pos = (seek_head(0, 0).len() + cluster.len()) as u64;
        let tags_pos = chap_pos + chapters.len() as u64;
        let body = [seek_head(chap_pos, tags_pos), cluster, chapters.to_vec(), tags].concat();
        let mut file = master(id::EBML, &[leaf(id::DOC_TYPE, b"matroska")]);
        ebml::write_id(&mut file, id::SEGMENT);
        ebml::write_size(&mut file, body.len() as u64);
        let data = file.len() as u64;
        let head = file.len() + seek_head(0, 0).len();
        file.extend_from_slice(&body);
        (file, head, data + chap_pos)
    }

    #[test]
    fn the_chapters_are_read_by_the_seek_head_before_the_tags() {
        let atom = master(id::CHAPTER_ATOM, &[leaf(id::CHAPTER_TIME_START, &[0])]);
        let chapters = master(id::CHAPTERS, &[master(id::EDITION_ENTRY, &[atom])]);
        let (file, head, at) = chapters_file(&chapters);
        let mut log = Vec::new();
        let m = drive_slice_log(
            &mut MetaAt::new(&file[..head], 1 << 20, 100, 1 << 20),
            &file,
            &mut log,
        );
        let m = m.unwrap();
        assert_eq!((m.chapters.as_slice(), m.error), (&chapters[..], None));
        assert!(!m.tags.is_empty(), "the Tags behind them");
        assert_eq!(log[0], Need { at, len: ELEMENT_HEAD }, "{log:?}");
        log.clear();
        let held = drive_slice_log(&mut MetaAt::new(&file, 1 << 20, 100, 1 << 20), &file, &mut log);
        assert_eq!(held.unwrap().chapters, chapters, "held in the head, read from it");
        assert!(log.is_empty(), "{log:?}");
        // past the cap, a wrong element and a broken head leave them out, never an error
        let big = master(id::CHAPTERS, &[leaf(id::VOID, &vec![0; MAX_CHAPTERS_LEN as usize])]);
        let (file, head, _) = chapters_file(&big);
        let m = drive_slice(&mut MetaAt::new(&file[..head], 1 << 20, 100, 1 << 20), &file).unwrap();
        assert!(m.chapters.is_empty() && m.error.is_none() && !m.tags.is_empty());
        for bad in [master(id::TAGS, &[]), vec![0x00; 16]] {
            let (file, head, _) = chapters_file(&bad);
            let m =
                drive_slice(&mut MetaAt::new(&file[..head], 1 << 20, 100, 1 << 20), &file).unwrap();
            assert!(m.chapters.is_empty() && m.error.is_none(), "{:?}", m.error);
        }
        // a head cut before Chapters its SeekHead leaves out is told where they lie
        let (mut file, head, at) = chapters_file(&chapters);
        let seek_id = file.windows(4).position(|w| w == id::CHAPTERS).unwrap();
        file[seek_id..seek_id + 4].copy_from_slice(id::CLUSTER);
        let blind = MetaOwned::new(file[..head].to_vec(), 1 << 20, 100, 1 << 20);
        assert!(drive_slice(&mut { blind }, &file).unwrap().chapters.is_empty());
        let told =
            MetaOwned::new(file[..head].to_vec(), 1 << 20, 100, 1 << 20).with_chapters(Some(at));
        assert_eq!(drive_slice(&mut { told }, &file).unwrap().chapters, chapters);
    }

    #[test]
    fn an_error_in_the_tags_still_walks_the_attachments() {
        let att = master(id::ATTACHMENTS, &[attached("art.png", "image/png", &[1, 2])]);
        let (mut file, head, tags_at, _) = meta_file(&att);
        // a Tags head that holds no element
        file[tags_at as usize] = 0x00;
        let m = drive_slice(&mut MetaAt::new(&file[..head], 1 << 20, 100, 1 << 20), &file).unwrap();
        assert!(
            matches!(m.error, Some(WalkError::Malformed { at }) if at == tags_at),
            "{:?}",
            m.error
        );
        assert_eq!(m.pictures.len(), 1, "the image behind them");
    }

    /// Past [`MAX_ATTACHMENTS`] attached files the walk ends, the images before them kept.
    #[test]
    fn the_attachments_walked_stop_at_the_attachment_cap() {
        let one = attached("art.png", "image/png", &[7; 16]);
        let att = master(id::ATTACHMENTS, &vec![one; MAX_ATTACHMENTS + 8]);
        let (file, head, _, _) = meta_file(&att);
        let walk = &mut MetaAt::new(&file[..head], 1 << 20, 100, 1 << 20);
        let meta = drive_slice(walk, &file).unwrap();
        assert!(meta.error.is_none(), "{:?}", meta.error);
        assert_eq!(meta.pictures.len(), MAX_ATTACHMENTS);
    }

    /// Images past the budget are left out unread, a cover drops those that are none to fit.
    #[test]
    fn the_images_kept_stay_within_the_byte_budget_covers_first() {
        let names = ["a.png", "b.png", "cover.jpg", "d.png", "big.png"];
        let files: Vec<_> =
            names.iter().map(|name| attached(name, "image/png", &[7; 40])).collect();
        let (file, head, _, _) = meta_file(&master(id::ATTACHMENTS, &files));
        let mut log = Vec::new();
        let walk = &mut MetaAt::new(&file[..head], 1 << 20, 100, 100);
        let meta = drive_slice_log(walk, &file, &mut log).unwrap();
        let kept: Vec<_> = meta.pictures.iter().map(|pic| pic.name.as_str()).collect();
        assert_eq!(kept, ["cover.jpg", "a.png"]);
        assert_eq!(log.iter().filter(|need| need.len == 40).count(), 3, "{log:?}");
    }

    /// Tiny covers that each drop an image read before them read no more than twice the budget.
    #[test]
    fn the_image_bytes_read_stay_within_twice_the_byte_budget() {
        let (one, budget) = (4_096usize, 8_192u64);
        let mut files = vec![attached("a.png", "image/png", &vec![3; one]); 2];
        for n in 0..200 {
            files.push(attached("cover.png", "image/png", &[9]));
            files.push(attached("art.png", "image/png", &vec![5; one - 1 - n]));
        }
        let (file, head, _, _) = meta_file(&master(id::ATTACHMENTS, &files));
        let mut log = Vec::new();
        let walk = &mut MetaAt::new(&file[..head], 1 << 20, one as u64, budget);
        let meta = drive_slice_log(walk, &file, &mut log).unwrap();
        let held: u64 = meta.pictures.iter().map(|pic| pic.data.len() as u64).sum();
        assert!(held <= budget, "{held}");
        assert_eq!(meta.pictures[0].name, "cover.png");
        let read: u64 =
            log.iter().filter(|need| need.len >= 1_000).map(|need| need.len as u64).sum();
        assert!(read <= 2 * budget, "image bytes read {read}, budget {budget}");
    }

    #[test]
    fn an_attached_file_of_a_flood_of_children_costs_a_bounded_run_of_reads() {
        let flood = vec![leaf(&[0xEC], b""); 10_000];
        let art = attached("art.png", "image/png", &[1, 2]);
        let att = master(id::ATTACHMENTS, &[master(id::ATTACHED_FILE, &flood), art]);
        let (file, head, ..) = meta_file(&att);
        let mut log = Vec::new();
        let mut meta = MetaAt::new(&file[..head], 1 << 20, 100, 1 << 20);
        let got = drive_slice_log(&mut meta, &file, &mut log).unwrap();
        assert_eq!(got.pictures.len(), 1, "the file behind it is read");
        assert!(log.len() < 100, "{} reads", log.len());
    }
}
