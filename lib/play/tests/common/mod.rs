//! Films whose sound and pictures say which moment of the film they are, and a player that hears
//! and sees them. A 10 ms block of sound holds the number of its moment as its sample value, a
//! picture holds it in its first pixels.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use profluens_containers::mkv::{MatroskaWriter, TrackConfig};
use profluens_core::batch::Inputs;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::{OfferDesc, ValueDesc};
use profluens_core::id::SrcPad;
use profluens_pipewire::{OutConfig, Renderer};
use profluens_play::{
    AudioTarget, Player, PlayerConfig, PlayerEvent, PresentedFrame, VideoDecoderFactory,
};
use profluens_vaapi::GpuFrameChannel;
use profluens_video::format::{
    FAMILY, FIELD_FPS, FIELD_HEIGHT, FIELD_PIXFMT, FIELD_WIDTH, RAW_ANY_OFFER,
};

const SIDE: u32 = 16;
const PICTURE_BYTES: usize = (SIDE * SIDE * 3 / 2) as usize;
/// The sound of a packet, two moments.
const PACKET_MS: u64 = 20;
const MOMENT_MS: u64 = 10;

/// A stretch of one track in ms of the film.
#[derive(Clone, Copy)]
pub struct Stretch {
    pub from: u64,
    pub to: u64,
}

pub const fn ms(from: u64, to: u64) -> Option<Stretch> {
    Some(Stretch { from, to })
}

/// A film whose moments count from `mark` on, so that two films tell apart.
#[derive(Clone, Copy)]
pub struct Film {
    pub mark: u16,
    pub picture: Option<Stretch>,
    pub picture_step: u64,
    pub sound: Option<Stretch>,
}

impl Film {
    pub const fn new(mark: u16, picture: Option<Stretch>, sound: Option<Stretch>) -> Self {
        Self { mark, picture, picture_step: 40, sound }
    }

    fn moment(&self, at_ms: u64) -> u16 {
        self.mark + (at_ms / MOMENT_MS) as u16
    }

    fn bytes(&self) -> Vec<u8> {
        let mut tracks = Vec::new();
        if self.picture.is_some() {
            tracks.push(TrackConfig::vp8(1, SIDE, SIDE));
        }
        if self.sound.is_some() {
            tracks.push(TrackConfig::audio(2, "A_PCM/INT/LIT", Vec::new(), 48_000.0, 2, 16));
        }
        let mut units: Vec<(u64, u64, Vec<u8>)> = Vec::new();
        if let Some(picture) = self.picture {
            for at in (picture.from..picture.to).step_by(self.picture_step as usize) {
                let mut unit = vec![0x10, 0, 0, 0x9D, 0x01, 0x2A, SIDE as u8, 0, SIDE as u8, 0];
                unit.extend_from_slice(&self.moment(at).to_le_bytes());
                units.push((at, 1, unit));
            }
        }
        if let Some(sound) = self.sound {
            for at in (sound.from..sound.to).step_by(PACKET_MS as usize) {
                let moments = [self.moment(at), self.moment(at + MOMENT_MS)];
                let unit = moments.iter().flat_map(|m| m.to_le_bytes().repeat(480 * 2)).collect();
                units.push((at, 2, unit));
            }
        }
        units.sort_by_key(|&(at, track, _)| (at, track));
        let ends = [self.picture, self.sound].into_iter().flatten().map(|stretch| stretch.to);
        let mut writer = MatroskaWriter::new(tracks);
        writer.enable_cues();
        writer.set_duration_ns(ends.max().unwrap_or(0) * 1_000_000);
        let mut out = Vec::new();
        writer.write_header(&mut out).unwrap();
        for (at, track, unit) in units {
            writer.write_frame(&mut out, track, at * 1_000_000, &unit, true).unwrap();
        }
        writer.finalize(&mut out);
        out
    }

    pub fn write(&self, name: &str) -> PathBuf {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.mkv"));
        std::fs::write(&path, self.bytes()).unwrap();
        path
    }
}

static SINKS: [PadDesc; 1] =
    [PadDesc { name: "sink", offers: &[OfferDesc { family: "vp8", fields: &[] }] }];
static SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &RAW_ANY_OFFER }];
static DESC: ElementDesc = ElementDesc {
    name: "moment_dec",
    sinks: &SINKS,
    srcs: &SRCS,
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

/// Puts the moment a packet names into a small raw picture.
struct MomentDec;

impl Element for MomentDec {
    fn desc(&self) -> &'static ElementDesc {
        &DESC
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if let Event::FormatChange(_) = event {
            let fields = [
                (FIELD_WIDTH, ValueDesc::Int(i64::from(SIDE))),
                (FIELD_HEIGHT, ValueDesc::Int(i64::from(SIDE))),
                (FIELD_PIXFMT, ValueDesc::Id("nv12")),
                (FIELD_FPS, ValueDesc::Rat(25, 1)),
            ];
            ctx.announce_format(SrcPad(0), FAMILY, &fields);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while ctx.room(SrcPad(0)) && !inputs.is_empty() {
            let Ok(Some(mut picture)) = ctx.try_alloc_sized(PICTURE_BYTES) else { break };
            let Some(unit) = inputs.pop() else { break };
            let bytes = unit.memory.data();
            picture.memory.as_mut_full()[..PICTURE_BYTES].fill(0);
            picture.memory.as_mut_full()[..2].copy_from_slice(&bytes[bytes.len() - 2..]);
            picture.memory.set_len(PICTURE_BYTES);
            (picture.pts, picture.duration) = (unit.pts, unit.duration);
            picture.flags = unit.flags;
            ctx.out(SrcPad(0)).push(picture);
        }
        Ok(Flow::Ok)
    }
}

struct Moments;

impl VideoDecoderFactory for Moments {
    fn create_video_decoder(
        &self,
        family: &str,
        _channel: Option<&Arc<GpuFrameChannel>>,
    ) -> Option<Box<dyn Element>> {
        (family == "vp8").then(|| Box::new(MomentDec) as Box<dyn Element>)
    }

    fn supports_video(&self, family: &str) -> bool {
        family == "vp8"
    }
}

/// What was heard and seen at one step of 10 ms. 0 is silence and no picture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Moment {
    pub heard: u16,
    pub seen: u16,
    /// The player's position in ms.
    pub position: u64,
}

pub struct Watched {
    pub player: Player,
    /// None for a film without sound.
    renderer: Option<Renderer>,
    pub moments: Vec<Moment>,
    /// The frames of sound the player gave.
    pub frames: usize,
    pub over: bool,
}

impl Watched {
    pub fn open(path: &Path, next: Option<&Path>) -> Self {
        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            video_decoder_factory: Some(Arc::new(Moments)),
            initial_next: next.map(Path::to_path_buf),
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(path, config).unwrap();
        player.set_audio_offset_ns(0).unwrap();
        let renderer = player.take_capture_renderer();
        Self { player, renderer, moments: Vec::new(), frames: 0, over: false }
    }

    /// Plays for `span_ms` of the device's time or until the player is done.
    pub fn play(&mut self, span_ms: u64) {
        let mut block = [0.0f32; 960];
        let begun = Instant::now();
        for step in 1..=span_ms / MOMENT_MS {
            if let Some(renderer) = &mut self.renderer {
                self.frames += renderer.render(&mut block);
            }
            let heard = (block[480] * 32_768.0).round() as u16;
            let due = begun + Duration::from_millis(step * MOMENT_MS);
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            let shown = |frame: Option<&PresentedFrame>| match frame {
                Some(PresentedFrame::Raw(raw)) => {
                    let bytes = raw.memory.data();
                    u16::from_le_bytes([bytes[0], bytes[1]])
                }
                _ => 0,
            };
            let seen = self.player.frame_slot().map_or(0, |slot| slot.with_latest(shown));
            let position = self.player.position().nanos().unwrap_or(0) / 1_000_000;
            self.moments.push(Moment { heard, seen, position });
            while let Some(event) = self.player.poll_event() {
                self.over |= matches!(event, PlayerEvent::Eos);
            }
            if self.over {
                break;
            }
        }
    }

    /// The largest difference between what is heard and seen at once in the moments from `from`
    /// on, in ms with the sound late as a value above 0.
    pub fn worst_apart(&self, from: usize) -> i64 {
        let both = self.moments[from..].iter().filter(|now| now.heard > 0 && now.seen > 0);
        both.map(|now| (i64::from(now.seen) - i64::from(now.heard)) * MOMENT_MS as i64)
            .max_by_key(|apart| apart.abs())
            .expect("sound and picture at once")
    }
}
