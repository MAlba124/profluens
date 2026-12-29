# `profluens_containers::mp4` — spec provenance and design notes

The ISO/IEC standards this crate is written against are **copyrighted and cannot be
vendored** (unlike the FLAC RFC 9639, the Matroska RFC 9559, or the Ogg RFC 3533 checked
into their crates' `spec/` directories). This file instead records the **exact editions**
each `§` citation in the source refers to, so a reviewer with access to the texts can
follow the code clause by clause, and so the citations do not silently drift between
standard revisions.

## Standards cited

- **ISO/IEC 14496-12** — *Information technology — Coding of audio-visual objects — Part
  12: ISO base media file format*. The box (atom) grammar: the `size`/`type` header, the
  `largesize`/`uuid` extensions (§4.2), FullBox version+flags (§4.2), and the container /
  leaf boxes the sample-table resolver reads. Citations in `src/mp4/boxes.rs` (e.g. `§8.7.4`
  for `stsc`) are to the **6th edition (2022)** clause numbering; the sample-table
  structure has been stable since the 2nd edition (2005), so the clause text is
  unambiguous even against an earlier printing. Sections used:
  - §4.2 Box / FullBox structure
  - §4.3 File Type Box (`ftyp`)
  - §8.1.1 Media Data Box (`mdat`)
  - §8.2.1/§8.2.2 Movie Box (`moov`) / Movie Header Box (`mvhd`)
  - §8.3.1/§8.3.2 Track Box (`trak`) / Track Header Box (`tkhd`)
  - §8.4.1–§8.4.4 Media Box (`mdia`) / Media Header (`mdhd`) / Handler (`hdlr`) /
    Media Information Box (`minf`)
  - §8.5.1/§8.5.2 Sample Table Box (`stbl`) / Sample Description Box (`stsd`)
  - §8.6.1.2 Decoding Time to Sample Box (`stts`)
  - §8.6.1.3 Composition Time to Sample Box (`ctts`) — v0 unsigned, v1 signed offsets
  - §8.6.2 Sync Sample Box (`stss`)
  - §8.6.5/§8.6.6 Edit Box (`edts`) / Edit List Box (`elst`)
  - §8.7.3.2/§8.7.3.3 Sample Size Box (`stsz`) / Compact Sample Size Box (`stz2`)
  - §8.7.4 Sample To Chunk Box (`stsc`)
  - §8.7.5 Chunk Offset Boxes (`stco` 32-bit, `co64` 64-bit)
  - §8.8.1/§8.8.4 Movie Extends Box (`mvex`) / Movie Fragment Box (`moof`) — read, see
    the Fragments section below.
  - §8.10.1 User Data Box (`udta`) / §8.11.1 Meta Box (`meta`) — the metadata path walked by
    `src/mp4/ilst.rs`. **`meta` is a FullBox**: four octets of version+flags precede its children.
  - §12.1.3 VisualSampleEntry, §12.2.3 AudioSampleEntry — the `stsd` entry layouts.

- **Apple, *QuickTime File Format Specification*, "Metadata" chapter** (the published
  developer documentation; freely available, not vendored because it is Apple's text). The
  iTunes metadata *item* scheme `src/mp4/ilst.rs` reads is Apple's, not ISO's, and has no clause
  numbers — citations in that file read "(QTFF Metadata)". Used for: the metadata item list
  (`ilst`) and the item-id-as-box-type convention; the item data atom (`data`) with its
  4-octet type indicator (type-set octet + 3-octet well-known type) and 4-octet locale
  indicator; the well-known types 0 (implicit), 1 (UTF-8), 13 (JPEG), 14 (PNG), 21 (BE signed
  integer); the `©`-prefixed (0xA9) legacy user-data ids `©nam`/`©ART`/`©alb`/`©day`/`©gen`/
  `©wrt`/`©cmt` plus `aART`, `trkn`, `disk`, `covr`, `gnre`; and the `----` freeform triple
  `mean` / `name` / `data` that carries ReplayGain. Also used, in `props_from_moov`, for the
  QuickTime **version-2 sound description** layout (an `f64` sample rate at octet 32 and a u32
  channel count at octet 40), which is how a `.mov` states a rate the ISO 16.16 field cannot
  hold. Clean-room: written from these standards only — no tag-library source was consulted.

- **ISO/IEC 14496-15** — *… Part 15: Carriage of network abstraction layer (NAL) unit
  structured video in the ISO base media file format*. The `AVCDecoderConfigurationRecord`
  (§5.3.3.1) and `HEVCDecoderConfigurationRecord` (§8.3.3.1) carried in the `avcC` / `hvcC`
  child of an `avc1` / `hvc1` sample entry. **This crate does not re-parse these records**:
  the identical record rides an MKV `CodecPrivate`, so `src/mp4/codec.rs` reuses `profluens-codec-parsers`'s
  already-tested `nal_head_from_config` (see "Reframer reuse" below). Edition: 2022.

- **RFC 6381** — *The 'Codecs' and 'Profiles' Parameters for "Bucket" Media Types*. The
  four-CC ⇒ codec family names in `src/mp4/codec.rs::family_for` follow the sample-entry
  four-CCs RFC 6381 §3.3 registers (`avc1`/`avc3`, `hvc1`/`hev1`, `vp09`, `av01`, `Opus`,
  `mp4a`). Not vendored (RFC text is freely available at rfc-editor.org).

## Reframer reuse (why `mp4` uses `mkv`)

`avc1`/`hvc1` sample entries store frames as **length-prefixed NAL units** and their
parameter sets in an `avcC`/`hvcC` configuration record — byte-for-byte the same record
Matroska carries in `CodecPrivate`, and the same length-prefixed → Annex B reframing MKV
Blocks need. Rather than copy the tested `parse_avcc`/`parse_hvcc` +
`length_prefixed_to_annex_b`, `mp4` depends on profluens-codec-parsers and uses `mkv`, reusing
`profluens_codec_parsers::record::nal_head_from_config` + `profluens_containers::mkv::Reframer`. One implementation, tested once. This
is **not** a container dependency: the MP4 box grammar, sample-table resolution, and
streaming slicer are all hand-written in this crate; only the codec-record parser (a
14496-15 concern, not a 14496-12 one) is shared.

## The oracle: ffmpeg's mov demuxer

`tests/mp4_oracle.rs` resolves the committed fixtures with our `Mp4Reader` and dumps their
packets with a live `ffprobe`, and asserts the two agree on sample count, track, file
offset, per-sample size (== the mdat slice length), keyframe flag, and the pts/dts
arithmetic. A resolution bug (a wrong `stsc` fold, an off-by-one `stco`) shows up as a
disagreement against an independent reader. It skips where ffprobe is absent. No MP4
library is a dependency of any kind.

## Progressive vs fragmented

- **Progressive** files (a single `moov` + `mdat`, `moov` before or after `mdat`) are the
  v1 target. The `Mp4Demux` constructor is handed the **file head through `moov`** (the
  same constructor-supplied-discovery model `MkvDemux` uses — a mid-pipeline element gets
  no input during preroll and the scheduler freezes topology after preroll), so the sample
  tables are resolved up front regardless of where `mdat` sits.
- **Fragmented** files (`moov` carrying `mvex`, then `moof`+`mdat` fragments; §8.8)
  resolve to their tracks and no sample. The samples are read off each `moof` as the
  stream arrives (`src/mp4/frag.rs`, and the walk in `src/mp4/reader.rs`), so the same reader
  takes a fragmented file and an init segment followed by media segments.

## Fragments (§8.8, §8.16.3)

- **What is read.** `mvex` with `trex` (a track's defaults) and `mehd` (the duration with
  the fragments). `moof` with one `traf` per track, its `tfhd` (base offset, defaults,
  `default-base-is-moof`, `duration-is-empty`), its `tfdt` (the decode time of its first
  sample) and its `trun` boxes (data offset, first sample flags, and per sample a
  duration, a size, flags and a composition offset, unsigned in version 0 and signed
  from version 1). `sidx` and `mfra`/`tfra`/`mfro` for the seek index. `styp`, `emsg`,
  `prft`, `free` and whatever the reader does not know are stepped over (§4.2).
- **Sample entries.** The samples of a `traf` are of the entry its `tfhd` names, else its `trex`
  (§8.8.3, §8.8.7), the first where there is none of that number. The track is of the default
  entry, or of the first one known where that is not, so the clear start of an encrypted movie
  plays.
- **Offsets.** A `tfhd` base offset is an offset in the stream as it is fed. With
  `default-base-is-moof`, or with neither in a `moof`'s first `traf`, it is the first
  octet of the `moof`. With neither in a later `traf` it is where the data of the
  `traf` before ended (§8.8.7). A `trun` with no data offset goes on where the run
  before it ended (§8.8.8).
- **Where the samples lie.** A run lies in the `mdat` it starts in. A `moof` is read with up to
  32 `mdat` boxes behind it, some muxers write one a track. QuickTime records the `mdat` ahead
  of its `moof`, so those behind no `moof` and with no sample of the tables are kept, up to
  256 MiB, and read with the next `moof` too. A fragment that stores a track's samples out of
  their order goes out by decode time where its `mdat` is no larger than that, else as stored.
  Pushed or pulled, a larger `mdat` ahead of its `moof` is not kept and its samples are lost.
- **Times.** A sample's decode time is its `tfdt` plus the durations before it, and with
  no `tfdt` the track goes on where its last fragment ended, the first one where the samples
  of the `moov` end. Of the edit list only the
  first edit's media time comes off and the empty edits ahead of it are added, all a
  fragmented movie writes. Pictures before that media time are stamped where the edit
  starts, and hidden but for the one its `trun` duration keeps up past it (§8.6.6). Every one
  is kept, also the groups no shown picture needs. A sync sample is one whose flags leave
  `sample_is_non_sync_sample` clear and do not say it depends on others, a `sample_depends_on`
  of 1 (§8.8.3.1, §8.6.4.3). A caption lasts as long as its row states,
  less what the edit cuts of it.
- **Media shown twice.** §8.7 lets chunks lie on the same octets, QuickTime movies cut from
  others have them. The walk goes on in the file and a pushed one cannot turn back, so a chunk
  over another of its track is left out where that one has the lower number, ffmpeg plays it
  again. Tracks over the same octets each put them out, as long as that stays within four times
  the octets walked, the track that passes it is left out.
- **Boxes cut short.** A `moov` that runs past the end of the file behind its media holds what
  is there of it, so do its `trak` boxes and a `udta` in it. Any other box past the end of its
  parent is not read, and a track that needs it is left out.
- **Compressed movies.** QTFF puts the movie in a `cmov`, a `dcom` that names the compression
  and a `cmvd` with its size and data. `zlib` is read, inflated to at most the stated size and
  64 MiB, and another one is `Mp4Error::Compression`. The chunk offsets in it are of the file. A
  reference movie (`rmra`) names other files and is not read, `Mp4Error::Unsupported`.
- **Fragments that overlap.** §8.8.12 does not say which wins where a `tfdt` lies inside the
  track's last fragment. What went out stays, a pushed stream cannot take it back, and the
  samples of the later one that decode by the start of its last are decoded and not shown, as
  ffmpeg does. A fragment that does not start inside the last one and end past it is a source that starts
  over, and plays whole.
- **One timeline across segments.** A source of segments flags the first buffer of each
  (`BufferFlags::SEGMENT`). With a `pts` the segment starts a stretch of the timeline at
  that stream time, and its `dts`, when set, is the media time that lands there. With no
  `dts` the earliest decode time of the first fragment behind the mark lands there. The
  empty edits that all its video and audio tracks have in common do not move it, a track
  later than the others stays later. A segment flagged with no `pts` goes on in the stretch
  it is in, also behind an init segment with another empty edit.
- **An init segment in the stream** (a `moov` behind the first) replaces the tracks when
  it describes as many, of the same kinds, and the pads send their codec head and their
  format again. One that repeats the last changes nothing. Any other is
  `Mp4Error::InitChanged`. In a file a seek starts at its first byte again, by its first `moov`.
- **Untrusted input.** A `moof` is gathered whole, up to 16 MiB, and read only once its
  `mdat` is known. A sample has to lie inside that `mdat`. Samples may share octets, all of
  them hold no more than the `mdat` does, so a fragment holds no more samples than its `mdat`
  has octets, and no more than 2^20. A sample of no octets is not carried. A `traf` that breaks
  a rule is cut where it does and said (`Mp4Reader::take_error`), the others are read. Where no
  box starts, by a size smaller than its header, a type that is no text or a `moof` too large,
  that is said and the walk goes on at the next `moof` that starts with an `mfhd` (§8.8.5). So it
  does at one inside a box that is not known or behind the samples of an `mdat`, whose size is
  damaged then. `free`, `skip` and `wide` are stepped over whole, editors leave old ones there. Zeroes
  are passed over the same way and not said. A `moov` of other tracks loses the stream. Behind
  a source of segments the walk starts over at the next one, and a file fails the element.
- **Length.** The `mehd`, else the end of the last fragment the `mfra` names
  (`Tables::last_fragment`), else the end of the last `sidx` of the chain behind the head,
  followed a read a fragment by the sizes each names (`frag::TailAt`,
  `Tables::sidx_chain`) up to `frag::MAX_SIDX_READS` reads, past which the length reached
  is scaled by bytes. An empty edit states no length. A `sidx` that references others is followed
  into the first, each of those ends where the next starts.
- **Seeking.** `Tables::fragments` is the index, from a `sidx` in the head and the chain behind it
  or from the `mfra` handed to `Mp4Reader::indexed`. Their times are presentation times with the
  edit list applied (§8.8.10, §8.16.3), so its media time is not taken off again. A reference of a
  `sidx` for video that states no access point (`starts_with_SAP` 0, `SAP_type` 0) is no place to
  restart. One with a type is from `SAP_delta_time` past its start on, or from its end on where a
  delta in the list cannot be true, MP4Box writes 0 and -1. A list that states none for any
  reference is taken as one that leaves it out, and every fragment listed counts. A seek ahead of
  the first access point stated starts at the first fragment. `Tables::restart` names the `moof`
  of the last indexed fragment at or before what any track needs, and with no index the first
  fragment, so a file with neither is sought by reading it from its first fragment to the target,
  all of it through the source and none of it through a decoder. Sound need not lie with the
  pictures of its time. A sound track with a list of its own is read from the fragment that names,
  one without from as far ahead as the most any fragment read so far, or the first and the last,
  stores it behind its pictures, up to 30 s. Behind the restart each track is let through by its
  stamps. Audio passes from its pre-roll ahead of the point. Video passes from the last sync
  sample at or before the point. A fragment need not start with one (§8.8.4), so the pictures from
  the last seen on are copied and held until one past the point, or the end of the stream, says
  that no later one comes before it. An H.264 or H.265 picture the flags leave out counts as one
  by its NAL types. At most 64 MiB are held, the rows that list the pictures counted. A larger
  group goes out from its key where the index or the fragments read before the seek name it as the
  last before the point, else video starts at the next key.
- **The times of a `tfra`** are those shown, by §8.8.10. GStreamer and Bento4 write the
  decode time, others count from the first sample or leave the edit list out. The first
  fragment, read with the head, says how far they are from its key as shown, and all are
  moved by that. A list whose times go back by more than a second as the fragments are stored
  is not read.
- **Lists that name fragments without a key.** ffmpeg names every fragment it cuts by time
  as one that starts with an access point. One read that holds no sync sample by the time
  listed leaves the index, and a restart at one not read goes back twice the longest stretch
  without a key seen, 12 s at least. The last fragment says it at open where the `mfra` named
  it, else the first ones read do.
- **Restarts without a `tfdt`.** A restart at a fragment that states no decode time takes it
  from the walk that came by it from the start, else from the track's own list. The first
  fragment says which time a `tfra` states, when its key is shown (§8.8.10) or decoded, with
  the edit list or without. A fragment is a place to restart where every track with samples
  is timed so, or where a chained `sidx` starts a segment. Where a list covers not every track
  and no listed fragment that starts no segment was read, a restart goes back to such a place
  up to 16 MiB, as MP4Box states the `tfdt` of a segment's first fragment alone. Past that the
  fragment is taken to state its own, and a track that does not starts on its packets' grid
  near the track that is timed. A pushed source cannot look back for the caption up, so with a
  text track such a movie is read from its first fragment there. So is one without a list on any
  source, MP4Box stores captions tens of seconds ahead of the pictures of their time.
- **Data ahead of its `moof`.** An `mfra` names the `moof`, so where the last one listed has its
  data ahead of it a restart goes to the one listed before and passes over that. So it does where
  the head holds an `mdat` with more than its header before any `moof` and the `moov` states no
  sample, until a walk finds the data of the first `moof` behind it. The one before is read for
  its decode times, so where fragments state none it is one whose times are known.
- **Not read.** `saio`/`saiz` and `senc` (encrypted samples) and `sbgp`/`sgpd` in a fragment.

## Sample descriptions (§8.5.2, §8.7.4)

Each `stsc` row names the `stsd` entry its chunks' samples are of. A track is described by the
entry of its first samples. Where a later sample names another entry the pad tells its format
again and sends that entry's codec head ahead of the sample, and so it does behind a seek,
whichever way it crossed the change. An entry that differs from the one before it in its
`data_reference_index`, a pixel aspect ratio, a bitrate or a name alone is no change. A row that
names an entry the `stsd` does not hold, or one that does not parse, or one past the 1024th, keeps
the entry of the row before. A track with an entry whose codec head is longer than 16 KiB keeps
the first alone, a change sends one again. Samples of an entry of another codec family than the
first (`encv` behind `avc1`) are left out with a warning, the pad stays what it was linked as.

## Random access points (§8.6.2, §8.9, §10.4)

The points a seek may land on are the samples of the `stss` and those of the `rap ` sample group
(`sgpd` and `sbgp` in the `stbl`), which holds the open points a writer leaves out of the `stss`.
The version 2 default entry of an `sgpd`, a compact `csgp` and `num_leading_samples` are not
read. A group of more than 2^20 samples is left out.
Where the `stbl` ends in octets that are no box and name an `stss`, which pictures are keys is not
known and none is called one. Such octets that name none are passed over, every picture is a key
then as in any file without an `stss`.

A sync sample of H.264 or H.265 is checked against its NAL types once read, a file without an
`stss` and one that flags every sample of a fragment call all of theirs keys. Behind a seek a
pulled flat file goes back to the random access point before. A source that cannot go back puts
nothing of the track out before the next one, or the next I picture of H.264 where the file calls
that a key. After 600 samples it takes the flag. A seek into a fragment whose samples are all
flagged sync starts at the last the NAL types name before the point, without any at its first.

Pictures shown before an open point and decoded behind it may refer to pictures before it. Where
a track starts at one, the start of the file or behind a seek, those are flagged decode only up
to the next key. The NAL types say which they are, RASL in HEVC, in H.264 all of those behind a
point that is no IDR. No other codec's are flagged. An edit that starts at such a picture
is decoded from the point before.

## H.264 without composition offsets

A track without a `ctts` whose SPS states a `max_num_reorder_frames` above 0 has the times its
pictures decode at alone. The demuxer orders them by picture order count and stamps the k-th
picture shown with the k-th time (`src/retime.rs`, as for AVI). Not in a fragmented movie, in
remux mode, for a track of several sample entries or one whose edits start inside the media.

## Edit lists (`elst`, §8.6.6)

The demuxer follows a progressive track's whole edit list (`src/mp4/edit.rs`). The list is read
in the movie timescale (`mvhd`) and put into the track's media timescale, a segment rounded
up so a sample that starts inside a segment rounded down into the coarse movie timescale
stays inside it, the starts summed in movie ticks so they do not drift.

- **Edits.** An edit at `media_rate` 1 presents the media `[media_time, media_time +
  duration)` from where the edits before it end on the presentation timeline. An empty edit
  (`media_time` -1) presents nothing for its duration, so a leading one starts the track
  later. A dwell (`media_rate` 0) presents nothing new for its duration, and a video sink
  keeps the picture shown before it. A segment duration of zero runs to the end of the
  media. An edit at another rate and those after it are not followed, nor any past the
  1024th, and the track warns on the bus (`Mp4Error::EditList`).
- **Edits that go back** in media time or show a part of it again. A list is cut into runs
  that go forward, the legs of the track (`src/mp4/stbl.rs`). A source that reads ranges
  plays one leg behind the other, video from the sync sample ahead of each. A sample's place
  is its file offset in the low 46 bits and its leg above them, so the walk, the seek index
  and the restarts order it as any other. A pushed file is read once, it plays the first leg
  and warns. So does a fragmented movie. What the legs show again is bounded, in octets by
  what `Limits` has left of its share of the file, in samples by 4 times the track's own and
  4096, all tracks out of one share in the order of movie time. Where it runs out every track is
  cut at that movie time, but for what it shows ahead of its first step back. So is a leg whose
  own chunks share octets refused.
- **The length a track states** bounds edits that go back. They are followed to the `tkhd`
  duration and a tick of the movie timescale, and the track warns of the rest. FFmpeg follows
  them all. A duration of 0 or all ones bounds nothing.
- **Sound a later leg's edit splits** is kept, stamped ahead of the edit by what the edit cuts of
  the packet, which the decoder drops. PCM is cut to the frame.
- **What plays of a list not followed.** The edits ahead of the one not followed, each where the list
  puts it, and nothing behind them. The last picture stays up and the sound falls silent. The
  track still lasts what its whole list spans. Each track goes by its own list, so tracks
  with the same list stop together and one that goes back alone stops while the others play
  on, in step either way. An edit at another rate that is the first of its track plays the
  media from its start on at the normal rate, from where the list puts it to the end of the
  media.
- **Samples.** A sample whose presentation time (`dts + ctts`) lies in an edit is stamped
  where the edit puts it, its decode time moved by as much. Video keeps, for each edit,
  every sample from the sync sample at or before its first picture to its last picture in
  decode order. Those outside every edit are marked hidden (`Sample::hidden`) and leave
  flagged `BufferFlags::DECODE_ONLY`. They are stamped at the start of the next edit, or
  the end of the last, which is at or before the first picture shown behind them, so a
  decoder that hides by stamp (the software shell in `profluens-video` keeps the stamps of
  the units so flagged and hides the first picture out under each) hides those and no
  other. The VA-API decoders take the flag with the unit. An audio sample ahead of the
  first edit is the encoder's priming. It is kept as before, and the first edit's media
  time is the track's declared delay, which the decoder cuts. That cut ends at time 0, so
  behind an empty edit the priming is flagged `DECODE_ONLY` too, all but the sample the edit
  splits, which is shown whole and starts early by what the edit cuts of it. The audio
  decoders here do not read the flag and put that priming out. Every other sample
  outside every edit is dropped from the index. The seek index, `Tables::restart` and the
  sample a track restarts at all go by the presentation stamps.
- **Audio across edits.** An audio decoder stamps by counting samples on from its first,
  so the audio of two edits back to back plays back to back, and a gap or a dwell between
  two edits of an audio track is not heard as silence.
- **Captions.** The caption up where an edit starts is shown from there for the rest of it, once in
  a run of edits. FFmpeg discards it. Of a fragmented movie the demuxer cuts it to the first edit.
- **Media in another file.** The samples of an entry whose data reference is an alias to another
  file are left out and their time kept (§8.7.2). The demuxer says so once a track. An edit that
  shows none but those is taken for an empty one, so the edits behind it do not count as going
  back. A track whose entries all lie elsewhere is not resolved. A fragment's samples are not
  looked at for it.
- **Duration.** A track lasts what its edit list spans where that differs from `mdhd` by
  more than one movie tick.
- **A list that presents nothing** (every edit past the media) is not followed. Only the
  first edit's media time comes off, as the reader did before it followed whole lists, and
  the track warns.

### The scanner's use of `elst` (`ilst::props_from_moov`)

Separate from the demuxer's shift above, the no-decode props path uses the edit list to answer
"how long does this file play". An MP4 states that three times — the sound track's `mdhd`
(media duration, fine timescale), its `elst` (presentation duration, coarse *movie* timescale),
and `mvhd` (the longest track's presentation duration) — and they disagree. Two guarded rules,
both measured against `ffprobe` over the 15 MP4/M4A files in the reference library:

* **The edit list wins over `mdhd` only when it differs by more than one movie tick.** A real
  priming trim (`media_time > 0`) moves the duration by tens of milliseconds. But the common
  `elst` is a single `media_time == 0` entry that trims nothing and merely restates `mdhd`
  rounded into the movie timescale — four of the 15 files are exactly that, and honouring them
  unconditionally puts the duration 0.17–0.87 ms *off* where `mdhd` alone is exact.
* **`mvhd` wins over the sound track only in a multi-track movie**, and again only past one
  movie tick. §8.2.2 defines `mvhd.duration` as the longest track's, so in a single-track file
  it *is* the sound track's and any excess is a stale header; in a movie with video it is the
  file's real playing time. This is what makes `ffmpeg_bar_test/output.mp4` report 427.734 s
  (`ffprobe`'s format duration is 427.733333) instead of the sound track's raw 427.745 s.

Empty edits (`media_time == -1`) contribute no duration in either rule: §8.6.6 makes them gaps,
and they present no media. Entry widths are handled at both versions (v0 32-bit, v1 64-bit).
The walk is hand-rolled rather than built on `boxes::parse_elst`, which returns a `Vec` — the
scanner path allocates nothing.

## Audio and text sample entries

- **`mp4a`** is AAC by its `esds` objectTypeIndication 0x40 or 0x66 to 0x68 with an
  AudioSpecificConfig (ISO/IEC 14496-1 section 7.2.6.6), and MPEG audio by 0x6B
  (ISO/IEC 11172-3) or 0x69 (ISO/IEC 13818-3), announced `mp3`, whose `esds` carries no
  DecoderSpecificInfo. A Layer II stream is announced `mp3` too, the MPEG audio decoders
  read the layer off each frame header. The registered types 0xA5 and 0xA6 are AC-3 and
  E-AC-3, 0xA9 is DTS and 0xDD is Vorbis, as FFmpeg writes it, its three headers Xiph laced
  in the DecoderSpecificInfo, or each behind its 16 bit length. Vorbis without them stays `bytes`.
- **`mlpa`** is Dolby TrueHD. Its samplerate is 32 bits whole and not 16.16, the rate and the
  channels are taken from the format_info of its `dmlp`.
- **QuickTime's own names** for codecs decoded here are mapped as FFmpeg maps them
  (`isom_tags.c`, `riff.c`), pictures in MPEG-1, MPEG-2 (HDV, IMX and XDCAM too), MPEG-4 ASP
  and VP8, sound in AC-3, DTS, MPEG audio and PCM. Motion JPEG, `ima4`, MACE, u-law, GSM and
  others no decoder here takes are `bytes`, their packets cut right all the same (below).
- **`fLaC`** is FLAC in ISOBMFF (the encapsulation the xiph flac repository publishes).
  Its `dfLa` is a FullBox of version 0 holding the native metadata
  blocks, STREAMINFO first. The demuxer rebuilds `fLaC` and those blocks into a native
  stream head, the last block flagged as such, which `flacdec` starts on and which is
  Matroska's `A_FLAC` CodecPrivate. A sample is one FLAC frame.
- **`alac`** is announced `alac` with its ALACSpecificConfig kept.
- **`text`** is QuickTime's, a `tx3g` sample but of Mac OS Roman where it is no UTF-8. That of a
  track a `chap` reference names holds titles and stays `bytes`.
- **`tx3g`** is 3GPP Timed Text (3GPP TS 26.245), what ffmpeg writes as
  `mov_text`. A sample is a 16-bit length and that much UTF-8 text, then style boxes,
  which are not read. It is announced `subtitle/srt` and the text goes out as the cue.
- **`wvtt`** is WebVTT in ISOBMFF (ISO/IEC 14496-30). A sample is a `vttc` per cue
  with its text in a `payl` box, its settings in `sttg` and its id in `iden`, which are not
  read, or a `vtte` for a gap. It is announced `subtitle/vtt` and each `payl` goes out as
  a cue.
- A cue lasts from its sample's time to the next sample of its track, the stretch the
  muxer gave it, the last one to the end of the track. A gap sample, a tx3g of length zero
  or a `vtte`, puts out nothing.
- **`stpp`** is TTML (ISO/IEC 14496-30), announced `subtitle/ttml`, which nothing
  here parses.

## Sound counted in frames

QuickTime counts sound in frames, one tick and one `stsz` entry each, with a size that need not be
what a frame takes. Such entries are read in groups, as FFmpeg's `mov_build_index` reads them.

- **PCM.** A size up to a frame's octets that all entries share is a frame, 1 being the usual
  one. A larger one is a frame where the timescale is the rate and every entry lasts a tick or
  where a chunk of such entries runs into the next, else a sample of its own.
- **Compressed sound** with one tick an entry has the packets its version 1 or 2 description
  states, or `ima4` and MACE by definition. A sample is the whole packets of up to 1024 frames.
  The ticks alone tell, a packet of MACE 6:1 is as large as the usual size of 1. Nothing here
  decodes these, their packets keep such a track from taking the file with it.
- A track of several PCM entries is grouped by the frame of the first.

## Not yet (v1 scope)

- **Edits at a rate other than 1 or 0**, and edits that go back in a fragmented movie (above).
- **Common encryption** (CENC). An `encv`/`enca` track is a `bytes` pad.
- **Codec-init via caps** — like `MkvDemux`, the head bytes are a constructor argument
  while codec-init negotiation is built; the sample entry's `avcC`/`hvcC` is emitted as an
  Annex B parameter-set head before the first frame instead.
- **What the muxer leaves out.** `src/mp4/writer.rs` and `src/mp4/mux.rs` write the box grammar
  this reader parses (2026-10-19). Not written: `colr`, `pasp`, a language, a faststart
  `moov`, `mfra` and `sidx`. The Dolby codecs have no sample entry here. `vp09` has one in
  `writer.rs` but `mp4mux` offers no VP9 family, so it is unreachable.
- **TTML** (`stpp`) is announced as `subtitle/ttml`, which no parser here reads.
