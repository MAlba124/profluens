//! `fixtures-tsduck <out>`, TSDuck-authored broadcast TS fixtures with tsanalyze and ffprobe
//! oracles.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::error::Error;
use crate::util;

const VIDEO_2S: &str = "testsrc2=size=128x96:rate=15:duration=2";
const TONE_2S: &str = "sine=frequency=440:sample_rate=48000:duration=2";
const VIDEO_3S: &str = "testsrc2=size=128x96:rate=15:duration=3";
const TONE_3S: &str = "sine=frequency=440:sample_rate=48000:duration=3";
const VIDEO_1S: &str = "testsrc2=size=128x96:rate=15:duration=1";
const TONE_1S_A: &str = "sine=frequency=440:sample_rate=48000:duration=1";
const TONE_1S_B: &str = "sine=frequency=660:sample_rate=48000:duration=1";

/// 90 kHz offset placing a ~1.4s stream ~1.0s before the 33-bit rollover.
const WRAP_SHIFT_90K: &str = "8589718592";

const PROBES: [(&str, &[&str]); 2] = [
    (
        "streams.txt",
        &[
            "-show_entries",
            "program=program_id:stream=index,id,codec_name,codec_type:stream_tags=language",
            "-of",
            "compact=nk=0",
        ],
    ),
    (
        "packets.csv",
        &["-show_entries", "packet=stream_index,pts,dts,size,pos,flags", "-of", "csv=p=0"],
    ),
];

const M2TS_PMT_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<tsduck>
  <PMT version="0" current="true" service_id="0x0001" PCR_PID="0x1011">
    <registration_descriptor format_identifier="0x48444D56"/>
    <component elementary_PID="0x1011" stream_type="0x1B"/>
    <component elementary_PID="0x1100" stream_type="0x0F">
      <ISO_639_language_descriptor>
        <language code="eng" audio_type="0x00"/>
      </ISO_639_language_descriptor>
    </component>
  </PMT>
</tsduck>
"#;

const DVB_PMT_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<tsduck>
  <PMT version="0" current="true" service_id="0x0001" PCR_PID="0x0100">
    <registration_descriptor format_identifier="0x48444D56"/>
    <component elementary_PID="0x0100" stream_type="0x24">
      <registration_descriptor format_identifier="0x48455643"/>
      <HEVC_video_descriptor profile_space="0" tier_flag="false" profile_idc="1" profile_compatibility_indication="0x60000000" progressive_source_flag="true" interlaced_source_flag="false" non_packed_constraint_flag="true" frame_only_constraint_flag="true" level_idc="93" HEVC_still_present_flag="false" HEVC_24hr_picture_present_flag="false" sub_pic_hrd_params_not_present="true" HDR_WCG_idc="2"/>
      <generic_descriptor tag="0xB0">01 00 10 35 10</generic_descriptor>
    </component>
    <component elementary_PID="0x0101" stream_type="0x06">
      <registration_descriptor format_identifier="0x45414333"/>
      <DVB_enhanced_AC3_descriptor mixinfoexists="false"/>
      <ISO_639_language_descriptor>
        <language code="fra" audio_type="0x00"/>
      </ISO_639_language_descriptor>
    </component>
    <component elementary_PID="0x0102" stream_type="0x06">
      <subtitling_descriptor>
        <subtitling language_code="nor" subtitling_type="0x10" composition_page_id="1" ancillary_page_id="2"/>
      </subtitling_descriptor>
    </component>
    <component elementary_PID="0x0103" stream_type="0x06">
      <teletext_descriptor>
        <teletext language_code="eng" teletext_type="1" page_number="100"/>
      </teletext_descriptor>
    </component>
  </PMT>
</tsduck>
"#;

const FIXTURE_FILES: &[(&str, &str)] = &[
    ("mpts", "ts"),
    ("mpts_other_pcr_jump", "ts"),
    ("m2ts_h264_aac", "m2ts"),
    ("fec204_h264_aac", "ts"),
    ("dvb_descriptors", "ts"),
    ("pmt_remap", "ts"),
    ("pcr_wrap", "ts"),
    ("impaired_loss_dup", "ts"),
    ("scrambled_burst", "ts"),
    ("clock_reset", "ts"),
];

fn ffmpeg() -> Command {
    let mut command = Command::new("ffmpeg");
    command.env_remove("LD_LIBRARY_PATH").args(["-v", "error", "-y", "-fflags", "+bitexact"]);
    command
}

fn tsduck_cmd(tool: &str) -> Command {
    if let Some(path) = util::which(OsStr::new(tool)) {
        return Command::new(path);
    }
    let mut command = Command::new("nix");
    command.args(["shell", "nixpkgs#tsduck", "-c", tool]);
    command
}

fn packet_pid(packet: &[u8; 188]) -> u16 {
    u16::from(packet[1] & 0x1F) << 8 | u16::from(packet[2])
}

fn packet_pusi(packet: &[u8; 188]) -> bool {
    packet[1] & 0x40 != 0
}

fn packet_has_pcr(packet: &[u8; 188]) -> bool {
    let afc = (packet[3] >> 4) & 3;
    afc >= 2 && packet[4] >= 7 && packet[5] & 0x10 != 0
}

fn packet_has_random_access(packet: &[u8; 188]) -> bool {
    let afc = (packet[3] >> 4) & 3;
    afc >= 2 && packet[4] >= 1 && packet[5] & 0x40 != 0
}

/// First packet index >= `min_index` carrying a PCR on `target_pid`.
fn find_pcr_packet(bytes: &[u8], min_index: usize, target_pid: u16) -> Result<usize, Error> {
    bytes
        .as_chunks::<188>()
        .0
        .iter()
        .enumerate()
        .skip(min_index)
        .find(|(_, packet)| packet_pid(packet) == target_pid && packet_has_pcr(packet))
        .map(|(index, _)| index)
        .ok_or_else(|| {
            Error::Parse(format!("no PCR packet on pid {target_pid:#x} after {min_index}"))
        })
}

/// Packet index of a PMT packet near the midpoint where the next audio packet starts a PES unit.
fn find_clean_remap_split(bytes: &[u8], pmt_pid: u16, audio_pid: u16) -> Result<usize, Error> {
    let packets = bytes.as_chunks::<188>().0;
    let start = packets.len() / 3;
    for index in start..packets.len() {
        if packet_pid(&packets[index]) != pmt_pid {
            continue;
        }
        let next_audio = packets[index + 1..].iter().find(|packet| packet_pid(packet) == audio_pid);
        if let Some(audio_pkt) = next_audio
            && packet_pusi(audio_pkt)
        {
            return Ok(index);
        }
    }
    Err(Error::Parse("no clean PMT-before-audio-PUSI split found".to_string()))
}

/// Non-PUSI video continuation packet index >= `min_index` with payload.
fn find_video_continuation(bytes: &[u8], min_index: usize, video_pid: u16) -> Result<usize, Error> {
    bytes
        .as_chunks::<188>()
        .0
        .iter()
        .enumerate()
        .skip(min_index)
        .find(|(_, packet)| {
            let afc = (packet[3] >> 4) & 3;
            packet_pid(packet) == video_pid && !packet_pusi(packet) && (afc & 1 != 0)
        })
        .map(|(index, _)| index)
        .ok_or_else(|| Error::Parse(format!("no continuation packet on pid {video_pid:#x}")))
}

/// Packet indices of video random-access PUSI packets on `video_pid`.
fn find_video_keyframes(bytes: &[u8], video_pid: u16) -> Vec<usize> {
    bytes
        .as_chunks::<188>()
        .0
        .iter()
        .enumerate()
        .filter(|(_, packet)| {
            packet_pid(packet) == video_pid
                && packet_pusi(packet)
                && packet_has_random_access(packet)
        })
        .map(|(index, _)| index)
        .collect()
}

/// Strip volatile wall-clock `time` object from tsanalyze JSON so fixtures stay reproducible.
fn strip_json_time_block(json_text: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut skipping = false;
    let mut brace_depth = 0usize;
    for line in json_text.lines() {
        let trimmed = line.trim();
        if !skipping && trimmed.starts_with("\"time\": {") {
            skipping = true;
            brace_depth = 0;
        }
        if skipping {
            for ch in line.chars() {
                if ch == '{' {
                    brace_depth += 1;
                } else if ch == '}' {
                    brace_depth = brace_depth.saturating_sub(1);
                }
            }
            if brace_depth == 0 {
                let block_had_trailing_comma = trimmed.ends_with(',');
                skipping = false;
                if !block_had_trailing_comma
                    && let Some(prev) = lines.iter_mut().rev().find(|item| !item.trim().is_empty())
                    && let Some(stripped) = prev.strip_suffix(',')
                {
                    *prev = stripped.to_string();
                }
            }
            continue;
        }
        lines.push(line.to_string());
    }
    let mut output = String::with_capacity(json_text.len());
    for line in lines {
        output.push_str(&line);
        output.push('\n');
    }
    output
}

fn encode_h264_aac(video_spec: &str, audio_spec: &str, output_path: &Path) -> Result<(), Error> {
    let mut command = ffmpeg();
    command
        .args(["-f", "lavfi", "-i", video_spec, "-f", "lavfi", "-i", audio_spec])
        .args([
            "-threads",
            "1",
            "-c:v",
            "libx264",
            "-profile:v",
            "baseline",
            "-crf",
            "28",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "15",
            "-bf",
            "0",
            "-c:a",
            "aac",
            "-b:a",
            "48k",
            "-ac",
            "2",
            "-metadata:s:a:0",
            "language=eng",
            "-flags",
            "+bitexact",
            "-f",
            "mpegts",
        ])
        .arg(output_path);
    util::run("ffmpeg", &mut command)
}

fn encode_hevc_ac3(output_path: &Path, dvb_eac3: bool) -> Result<(), Error> {
    let mut command = ffmpeg();
    command.args(["-f", "lavfi", "-i", VIDEO_2S, "-f", "lavfi", "-i", TONE_2S]).args([
        "-threads",
        "1",
        "-c:v",
        "libx265",
        "-x265-params",
        "log-level=error:keyint=15:bframes=0:crf=30:frame-threads=1",
        "-pix_fmt",
        "yuv420p",
    ]);
    if dvb_eac3 {
        command.args([
            "-c:a",
            "eac3",
            "-b:a",
            "48k",
            "-ac",
            "2",
            "-metadata:s:a:0",
            "language=fra",
            "-mpegts_flags",
            "system_b",
        ]);
    } else {
        command.args(["-c:a", "ac3", "-b:a", "48k", "-ac", "2", "-metadata:s:a:0", "language=nor"]);
    }
    command.args(["-flags", "+bitexact", "-f", "mpegts"]).arg(output_path);
    util::run("ffmpeg", &mut command)
}

fn run_tsp(args: &[&str]) -> Result<(), Error> {
    let mut command = tsduck_cmd("tsp");
    command.args(args);
    util::run_silent("tsp", &mut command)
}

fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn build_mpts_fixtures(
    work_dir: &Path,
    out_dir: &Path,
    base_h264: &Path,
    base_hevc_ac3: &Path,
) -> Result<(), Error> {
    let prog101 = work_dir.join("prog101.ts");
    let prog202 = work_dir.join("prog202.ts");
    let p101_s = path_str(&prog101);
    let p202_s = path_str(&prog202);
    let base_h264_s = path_str(base_h264);
    let base_hevc_s = path_str(base_hevc_ac3);
    let mpts_out = path_str(&out_dir.join("mpts.ts"));

    run_tsp(&[
        "-I",
        "file",
        &base_h264_s,
        "-P",
        "pat",
        "--ts-id",
        "0x0042",
        "-P",
        "svrename",
        "1",
        "--id",
        "101",
        "--name",
        "Prog101",
        "--provider",
        "TSDuck",
        "-P",
        "remap",
        "0x1000=0x0200",
        "0x0100=0x0201",
        "0x0101=0x0202",
        "-P",
        "pat",
        "--add-service",
        "202/0x0300",
        "-O",
        "file",
        &p101_s,
    ])?;
    run_tsp(&[
        "-I",
        "file",
        &base_hevc_s,
        "-P",
        "pat",
        "--ts-id",
        "0x0042",
        "-P",
        "svrename",
        "1",
        "--id",
        "202",
        "--name",
        "Prog202",
        "--provider",
        "TSDuck",
        "-P",
        "remap",
        "0x1000=0x0300",
        "0x0100=0x0301",
        "0x0101=0x0302",
        "-O",
        "file",
        &p202_s,
    ])?;
    run_tsp(&[
        "-I",
        "file",
        "--interleave=1",
        "--label-base",
        "1",
        &p101_s,
        &p202_s,
        "-P",
        "psimerge",
        "--main-label",
        "1",
        "--merge-label",
        "2",
        "-P",
        "filter",
        "--negate",
        "--pid",
        "0x1FFF",
        "-P",
        "continuity",
        "--fix",
        "--no-replicate-duplicated",
        "-O",
        "file",
        &mpts_out,
    ])?;
    build_mpts_pcr_jump(work_dir, out_dir, &prog101, &prog202)
}

fn build_mpts_pcr_jump(
    work_dir: &Path,
    out_dir: &Path,
    prog101: &Path,
    prog202: &Path,
) -> Result<(), Error> {
    let p101_s = path_str(prog101);
    let p202_s = path_str(prog202);
    let prog202_jump = work_dir.join("prog202_jump.ts");
    let p202_jump_s = path_str(&prog202_jump);
    let jump_out = path_str(&out_dir.join("mpts_other_pcr_jump.ts"));

    let prog202_bytes = util::read(prog202)?;
    let prog202_keys = find_video_keyframes(&prog202_bytes, 0x0301);
    if prog202_keys.len() < 2 {
        return Err(Error::Parse("expected at least 2 keyframes in program 202".to_string()));
    }
    let jump_pkt = prog202_keys[1];
    let jump_from = format!("{jump_pkt}-");
    let jump_exact = format!("{jump_pkt}-{jump_pkt}");
    run_tsp(&[
        "-I",
        "file",
        &p202_s,
        "-P",
        "filter",
        "--interval",
        &jump_from,
        "--set-label",
        "1",
        "-P",
        "pcredit",
        "--only-label",
        "1",
        "--unit",
        "millisecond",
        "--add-pcr",
        "10000",
        "--add-pts",
        "10000",
        "--add-dts",
        "10000",
        "-P",
        "filter",
        "--interval",
        &jump_exact,
        "--set-label",
        "2",
        "-P",
        "craft",
        "--only-label",
        "2",
        "--discontinuity",
        "-O",
        "file",
        &p202_jump_s,
    ])?;
    run_tsp(&[
        "-I",
        "file",
        "--interleave=1",
        "--label-base",
        "1",
        &p101_s,
        &p202_jump_s,
        "-P",
        "psimerge",
        "--main-label",
        "1",
        "--merge-label",
        "2",
        "-P",
        "filter",
        "--negate",
        "--pid",
        "0x1FFF",
        "-P",
        "continuity",
        "--fix",
        "--no-replicate-duplicated",
        "-O",
        "file",
        &jump_out,
    ])
}

fn build_framing_and_descriptor_fixtures(
    work_dir: &Path,
    out_dir: &Path,
    base_h264: &Path,
    base_hevc_eac3: &Path,
) -> Result<(), Error> {
    let raw_m2ts = work_dir.join("raw_h264_aac.m2ts");
    let mut m2ts_enc = ffmpeg();
    m2ts_enc
        .args(["-f", "lavfi", "-i", VIDEO_2S, "-f", "lavfi", "-i", TONE_2S])
        .args([
            "-threads",
            "1",
            "-c:v",
            "libx264",
            "-profile:v",
            "baseline",
            "-crf",
            "28",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "15",
            "-bf",
            "0",
            "-c:a",
            "aac",
            "-b:a",
            "48k",
            "-ac",
            "2",
            "-metadata:s:a:0",
            "language=eng",
            "-flags",
            "+bitexact",
            "-mpegts_m2ts_mode",
            "1",
            "-muxrate",
            "220000",
            "-f",
            "mpegts",
        ])
        .arg(&raw_m2ts);
    util::run("ffmpeg", &mut m2ts_enc)?;

    let m2ts_pmt_path = work_dir.join("m2ts_pmt.xml");
    util::write(&m2ts_pmt_path, M2TS_PMT_XML.as_bytes())?;
    let raw_m2ts_s = path_str(&raw_m2ts);
    let m2ts_pmt_s = path_str(&m2ts_pmt_path);
    let m2ts_out = path_str(&out_dir.join("m2ts_h264_aac.m2ts"));
    run_tsp(&[
        "-I",
        "file",
        "--format",
        "M2TS",
        &raw_m2ts_s,
        "-P",
        "pat",
        "--ts-id",
        "0x0019",
        "-P",
        "inject",
        "--replace",
        "--pid",
        "0x0100",
        &m2ts_pmt_s,
        "-O",
        "file",
        "--format",
        "M2TS",
        &m2ts_out,
    ])?;

    let base_h264_s = path_str(base_h264);
    let fec_out = path_str(&out_dir.join("fec204_h264_aac.ts"));
    run_tsp(&["-I", "file", &base_h264_s, "-O", "file", "--format", "RS204", &fec_out])?;

    let pmt_xml_path = work_dir.join("dvb_pmt.xml");
    util::write(&pmt_xml_path, DVB_PMT_XML.as_bytes())?;
    let eac3_s = path_str(base_hevc_eac3);
    let dvb_xml_s = path_str(&pmt_xml_path);
    let dvb_out = path_str(&out_dir.join("dvb_descriptors.ts"));
    run_tsp(&[
        "-I",
        "file",
        &eac3_s,
        "-P",
        "inject",
        "--replace",
        "--pid",
        "0x1000",
        &dvb_xml_s,
        "-O",
        "file",
        &dvb_out,
    ])
}

fn build_remap_and_wrap_fixtures(
    work_dir: &Path,
    out_dir: &Path,
    base_h264: &Path,
) -> Result<(), Error> {
    let base_h264_bytes = util::read(base_h264)?;
    let remap_split = find_clean_remap_split(&base_h264_bytes, 0x1000, 0x0101)?;
    let remap_a = work_dir.join("remap_a.ts");
    let remap_b = work_dir.join("remap_b.ts");
    let remap_b_out = work_dir.join("remap_b_out.ts");
    util::write(&remap_a, &base_h264_bytes[..remap_split * 188])?;
    util::write(&remap_b, &base_h264_bytes[remap_split * 188..])?;

    let remap_a_s = path_str(&remap_a);
    let remap_b_s = path_str(&remap_b);
    let remap_b_out_s = path_str(&remap_b_out);
    let remap_out = path_str(&out_dir.join("pmt_remap.ts"));
    run_tsp(&[
        "-I",
        "file",
        &remap_b_s,
        "-P",
        "pmt",
        "--pmt-pid",
        "0x1000",
        "--move-pid",
        "0x0101/0x0111",
        "--increment-version",
        "-P",
        "remap",
        "--no-psi",
        "0x0101=0x0111",
        "-O",
        "file",
        &remap_b_out_s,
    ])?;
    run_tsp(&[
        "-I",
        "file",
        &remap_a_s,
        &remap_b_out_s,
        "-P",
        "continuity",
        "--fix",
        "-O",
        "file",
        &remap_out,
    ])?;

    let base_h264_s = path_str(base_h264);
    let wrap_out = path_str(&out_dir.join("pcr_wrap.ts"));
    run_tsp(&[
        "-I",
        "file",
        &base_h264_s,
        "-P",
        "pcredit",
        "--unit",
        "pts",
        "--add-pcr",
        WRAP_SHIFT_90K,
        "--add-pts",
        WRAP_SHIFT_90K,
        "--add-dts",
        WRAP_SHIFT_90K,
        "-O",
        "file",
        &wrap_out,
    ])
}

fn build_impairment_and_reset_fixtures(
    work_dir: &Path,
    out_dir: &Path,
    base_h264: &Path,
    base_long: &Path,
    base_part1: &Path,
    base_part2: &Path,
) -> Result<(), Error> {
    let base_h264_bytes = util::read(base_h264)?;
    let drop_pkt = find_video_continuation(&base_h264_bytes, 40, 0x0100)?;
    let dropped_path = work_dir.join("dropped.ts");
    let base_h264_s = path_str(base_h264);
    let dropped_s = path_str(&dropped_path);
    let drop_range = format!("{drop_pkt}-{drop_pkt}");
    run_tsp(&[
        "-I",
        "file",
        &base_h264_s,
        "-P",
        "filter",
        "--interval",
        &drop_range,
        "--negate",
        "-O",
        "file",
        &dropped_s,
    ])?;

    let dropped_bytes = util::read(&dropped_path)?;
    let dup_pkt = find_video_continuation(&dropped_bytes, drop_pkt + 35, 0x0100)?;
    let dup_range = format!("{}-{}", dup_pkt * 2, dup_pkt * 2 + 1);
    let impaired_out = path_str(&out_dir.join("impaired_loss_dup.ts"));
    run_tsp(&[
        "--add-input-stuffing",
        "1/1",
        "-I",
        "file",
        &dropped_s,
        "-P",
        "filter",
        "--interval",
        &dup_range,
        "--set-label",
        "1",
        "-P",
        "duplicate",
        "--only-label",
        "1",
        "--unchecked",
        "0x0100=0x0100",
        "-P",
        "filter",
        "--negate",
        "--pid",
        "0x1FFF",
        "-O",
        "file",
        "--add-start-stuffing",
        "6",
        "--add-stop-stuffing",
        "6",
        &impaired_out,
    ])?;

    let long_bytes = util::read(base_long)?;
    let keyframes = find_video_keyframes(&long_bytes, 0x0100);
    if keyframes.len() < 3 {
        return Err(Error::Parse(format!(
            "expected at least 3 video keyframes in 3s clip, got {}",
            keyframes.len()
        )));
    }
    let scramble_range = format!("{}-{}", keyframes[1], keyframes[2].saturating_sub(1));
    let long_s = path_str(base_long);
    let scramble_out = path_str(&out_dir.join("scrambled_burst.ts"));
    run_tsp(&[
        "-I",
        "file",
        &long_s,
        "-P",
        "filter",
        "--interval",
        &scramble_range,
        "--set-label",
        "1",
        "-P",
        "scrambler",
        "--only-label",
        "1",
        "--pid",
        "0x0100",
        "--pid",
        "0x0101",
        "--cw",
        "0123456789ABCDEF",
        "-O",
        "file",
        &scramble_out,
    ])?;
    build_clock_reset(work_dir, out_dir, base_part1, base_part2)
}

fn build_clock_reset(
    work_dir: &Path,
    out_dir: &Path,
    base_part1: &Path,
    base_part2: &Path,
) -> Result<(), Error> {
    let part1_shifted = work_dir.join("part1_shifted.ts");
    let part2_discont = work_dir.join("part2_discont.ts");
    let part1_s = path_str(base_part1);
    let part2_s = path_str(base_part2);
    let p1_shift_s = path_str(&part1_shifted);
    let p2_disc_s = path_str(&part2_discont);
    let reset_out = path_str(&out_dir.join("clock_reset.ts"));
    run_tsp(&[
        "-I",
        "file",
        &part1_s,
        "-P",
        "pcredit",
        "--unit",
        "millisecond",
        "--add-pcr",
        "20000",
        "--add-pts",
        "20000",
        "--add-dts",
        "20000",
        "-O",
        "file",
        &p1_shift_s,
    ])?;
    let part2_bytes = util::read(base_part2)?;
    let part2_first_pcr = find_pcr_packet(&part2_bytes, 0, 0x0100)?;
    let pcr_range = format!("{part2_first_pcr}-{part2_first_pcr}");
    run_tsp(&[
        "-I",
        "file",
        &part2_s,
        "-P",
        "filter",
        "--interval",
        &pcr_range,
        "--set-label",
        "1",
        "-P",
        "craft",
        "--only-label",
        "1",
        "--discontinuity",
        "-O",
        "file",
        &p2_disc_s,
    ])?;
    run_tsp(&[
        "-I",
        "file",
        &p1_shift_s,
        &p2_disc_s,
        "-P",
        "continuity",
        "--fix",
        "-O",
        "file",
        &reset_out,
    ])
}

fn write_oracles(out_dir: &Path, stem: &str, ext: &str) -> Result<(), Error> {
    let stream_path = out_dir.join(format!("{stem}.{ext}"));

    // TSDuck strict ISO 13818-1 / DVB analysis oracle.
    let mut analyze = tsduck_cmd("tsanalyze");
    analyze.args(["--json"]).arg(&stream_path);
    let raw_json = util::capture("tsanalyze", &mut analyze)?;
    let clean_json = strip_json_time_block(&String::from_utf8_lossy(&raw_json));
    util::write(&out_dir.join(format!("{stem}.tsduck.json")), clean_json.as_bytes())?;

    // FFprobe stream and packet oracle.
    for (suffix, probe_args) in PROBES {
        let table_path = out_dir.join(format!("{stem}.{suffix}"));
        let file = File::create(&table_path).map_err(|err| util::io_err(&table_path, err))?;
        let mut command = Command::new("ffprobe");
        command
            .env_remove("LD_LIBRARY_PATH")
            .args(["-v", "error"])
            .args(probe_args)
            .arg(&stream_path);
        util::exec("ffprobe", command.stdout(Stdio::from(file)), true)?;
    }
    Ok(())
}

fn capture_version_line(tool: &str, command: &mut Command) -> Result<String, Error> {
    let output =
        command.output().map_err(|source| Error::Spawn { tool: tool.to_string(), source })?;
    if !output.status.success() {
        return Err(Error::Tool {
            tool: tool.to_string(),
            status: output.status,
            stderr: util::tail(&output.stderr),
        });
    }
    let primary = String::from_utf8_lossy(&output.stdout);
    let fallback = String::from_utf8_lossy(&output.stderr);
    let line = primary
        .lines()
        .chain(fallback.lines())
        .map(str::trim)
        .find(|entry| !entry.is_empty())
        .ok_or_else(|| Error::Parse(format!("{tool} --version produced empty output")))?;
    Ok(line.to_string())
}

fn write_versions(out_dir: &Path) -> Result<(), Error> {
    let tsp_line = capture_version_line("tsp", tsduck_cmd("tsp").arg("--version"))?;
    let mut ffmpeg_cmd = Command::new("ffmpeg");
    ffmpeg_cmd.env_remove("LD_LIBRARY_PATH").arg("-version");
    let ffmpeg_line = capture_version_line("ffmpeg", &mut ffmpeg_cmd)?;

    let mut text = String::new();
    let _ = writeln!(text, "{tsp_line}");
    let _ = writeln!(text, "{ffmpeg_line}");
    util::write(&out_dir.join("VERSIONS"), text.as_bytes())
}

/// `fixtures-tsduck <out>`, generate TSDuck broadcast TS fixtures and dual oracles.
pub fn fixtures(out_dir: &Path) -> Result<(), Error> {
    util::mkdir_p(out_dir)?;
    let work = util::temp_dir("tsduck")?;
    let work_dir = &work.path;

    let base_h264 = work_dir.join("base_h264_aac.ts");
    let base_hevc_ac3 = work_dir.join("base_hevc_ac3.ts");
    let base_hevc_eac3 = work_dir.join("base_hevc_eac3_dvb.ts");
    let base_long = work_dir.join("base_h264_aac_3s.ts");
    let base_part1 = work_dir.join("base_part1.ts");
    let base_part2 = work_dir.join("base_part2.ts");

    encode_h264_aac(VIDEO_2S, TONE_2S, &base_h264)?;
    encode_hevc_ac3(&base_hevc_ac3, false)?;
    encode_hevc_ac3(&base_hevc_eac3, true)?;
    encode_h264_aac(VIDEO_3S, TONE_3S, &base_long)?;
    encode_h264_aac(VIDEO_1S, TONE_1S_A, &base_part1)?;
    encode_h264_aac(VIDEO_1S, TONE_1S_B, &base_part2)?;

    build_mpts_fixtures(work_dir, out_dir, &base_h264, &base_hevc_ac3)?;
    build_framing_and_descriptor_fixtures(work_dir, out_dir, &base_h264, &base_hevc_eac3)?;
    build_remap_and_wrap_fixtures(work_dir, out_dir, &base_h264)?;
    build_impairment_and_reset_fixtures(
        work_dir,
        out_dir,
        &base_h264,
        &base_long,
        &base_part1,
        &base_part2,
    )?;

    for &(stem, ext) in FIXTURE_FILES {
        write_oracles(out_dir, stem, ext)?;
    }
    write_versions(out_dir)?;

    let mut total_bytes = 0u64;
    for &(stem, ext) in FIXTURE_FILES {
        let path = out_dir.join(format!("{stem}.{ext}"));
        let size = std::fs::metadata(&path).map_err(|err| util::io_err(&path, err))?.len();
        total_bytes += size;
        println!("{stem}.{ext:<4} {:>7} bytes", size);
    }
    println!("total        {:>7} bytes", total_bytes);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_packet(pid: u16, pusi: bool, has_pcr: bool, random_access: bool) -> [u8; 188] {
        let mut packet = [0xFFu8; 188];
        packet[0] = 0x47;
        packet[1] = (if pusi { 0x40 } else { 0 }) | ((pid >> 8) as u8 & 0x1F);
        packet[2] = pid as u8;
        if has_pcr || random_access {
            packet[3] = 0x30;
            packet[4] = if has_pcr { 7 } else { 1 };
            packet[5] = (if has_pcr { 0x10 } else { 0 }) | (if random_access { 0x40 } else { 0 });
        } else {
            packet[3] = 0x10;
        }
        packet
    }

    #[test]
    fn strip_json_time_block_removes_nested_wall_clock() {
        let sample = "{\n  \"tables\": [],\n  \"time\": {\n    \"local\": {\n      \"a\": 1\n    }\n  },\n  \"ts\": {\n    \"id\": 1\n  }\n}\n";
        let cleaned = strip_json_time_block(sample);
        assert!(!cleaned.contains("\"time\""));
        assert!(cleaned.contains("\"tables\": []"));
        assert!(cleaned.contains("\"ts\": {"));

        // Single-line time object in the middle.
        let single_line = "{\n  \"tables\": [],\n  \"time\": {},\n  \"ts\": {\"id\": 1}\n}\n";
        let cleaned_single = strip_json_time_block(single_line);
        assert_eq!(cleaned_single, "{\n  \"tables\": [],\n  \"ts\": {\"id\": 1}\n}\n");

        // Last-key time block removes the preceding line's trailing comma.
        let trailing_multi = "{\n  \"ts\": {\"id\": 1},\n  \"time\": {\n    \"a\": 2\n  }\n}\n";
        assert_eq!(strip_json_time_block(trailing_multi), "{\n  \"ts\": {\"id\": 1}\n}\n");

        let trailing_single = "{\n  \"ts\": {\"id\": 1},\n  \"time\": {}\n}\n";
        assert_eq!(strip_json_time_block(trailing_single), "{\n  \"ts\": {\"id\": 1}\n}\n");
    }

    #[test]
    fn packet_helpers_locate_pcr_keyframes_and_remap_split() {
        let mut stream = Vec::new();
        for _ in 0..6 {
            stream.extend_from_slice(&make_packet(0x0100, false, false, false));
        }
        stream.extend_from_slice(&make_packet(0x0100, true, true, true));
        stream.extend_from_slice(&make_packet(0x1000, true, false, false));
        stream.extend_from_slice(&make_packet(0x0101, true, false, false));
        stream.extend_from_slice(&make_packet(0x0100, false, false, false));

        assert_eq!(find_pcr_packet(&stream, 0, 0x0100).ok(), Some(6));
        assert_eq!(find_video_keyframes(&stream, 0x0100), vec![6]);
        assert_eq!(find_clean_remap_split(&stream, 0x1000, 0x0101).ok(), Some(7));
        assert_eq!(find_video_continuation(&stream, 7, 0x0100).ok(), Some(9));
    }
}
