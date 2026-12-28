use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

use crate::error::Error;
use crate::util;

/// Default parallel CBMC workers. Each worker can take a few gigabytes of RAM.
const DEFAULT_JOBS: &str = "2";

/// Needed by Kani 0.68.0's bundled nightly rustc (2026-08-20) to build `stein-arena`.
const ALLOCATOR_API_FLAG: &str = "-Z crate-attr=feature(allocator_api)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Suite {
    All,
    Core,
    Bits,
    Ebml,
    Boxes,
    Mpegts,
    Ps,
    Ogg,
    Bitstream,
}

impl Suite {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "all" => Some(Self::All),
            "core" => Some(Self::Core),
            "bits" => Some(Self::Bits),
            "ebml" => Some(Self::Ebml),
            "boxes" => Some(Self::Boxes),
            "mpegts" => Some(Self::Mpegts),
            "ps" => Some(Self::Ps),
            "ogg" => Some(Self::Ogg),
            "bitstream" => Some(Self::Bitstream),
            _ => None,
        }
    }
}

struct Target {
    label: &'static str,
    args: &'static [&'static str],
}

const CORE_TARGET: Target = Target { label: "core", args: &["kani", "-p", "profluens-core"] };

const BITS_TARGET: Target =
    Target { label: "bits", args: &["kani", "-p", "profluens-codec-parsers"] };

const EBML_TARGET: Target = Target {
    label: "ebml",
    args: &[
        "kani",
        "-p",
        "profluens-containers",
        "--no-default-features",
        "--features",
        "mkv_demux,mkv_mux",
    ],
};

const BOXES_TARGET: Target = Target {
    label: "boxes",
    args: &[
        "kani",
        "-p",
        "profluens-containers",
        "--no-default-features",
        "--features",
        "mp4_demux",
    ],
};

const MPEGTS_TARGET: Target = Target {
    label: "mpegts",
    args: &[
        "kani",
        "-p",
        "profluens-containers",
        "--no-default-features",
        "--features",
        "ts_demux",
    ],
};

const PS_TARGET: Target = Target {
    label: "ps",
    args: &[
        "kani",
        "-p",
        "profluens-containers",
        "--no-default-features",
        "--features",
        "ps_demux",
    ],
};

const OGG_TARGET: Target = Target {
    label: "ogg",
    args: &[
        "kani",
        "-p",
        "profluens-containers",
        "--no-default-features",
        "--features",
        "ogg_demux",
    ],
};

const BITSTREAM_TARGET: Target =
    Target { label: "bitstream", args: &["kani", "-p", "profluens-bitstream"] };

pub fn run(root: &Path, suite: Suite) -> Result<(), Error> {
    let cargo = cargo_bin();
    if !kani_installed(root, &cargo) {
        return Err(Error::Missing(
            "cargo-kani is not installed (run `cargo install --locked kani-verifier && cargo kani setup`)"
                .to_string(),
        ));
    }

    let jobs = util::env_nonempty("KANI_JOBS")
        .and_then(|val| val.into_string().ok())
        .unwrap_or_else(|| DEFAULT_JOBS.to_string());
    let rustflags = rustflags_with_allocator_api(std::env::var("RUSTFLAGS").ok().as_deref());

    let targets: &[&Target] = match suite {
        Suite::All => &[
            &CORE_TARGET,
            &BITS_TARGET,
            &EBML_TARGET,
            &BOXES_TARGET,
            &MPEGTS_TARGET,
            &PS_TARGET,
            &OGG_TARGET,
            &BITSTREAM_TARGET,
        ],
        Suite::Core => &[&CORE_TARGET],
        Suite::Bits => &[&BITS_TARGET],
        Suite::Ebml => &[&EBML_TARGET],
        Suite::Boxes => &[&BOXES_TARGET],
        Suite::Mpegts => &[&MPEGTS_TARGET],
        Suite::Ps => &[&PS_TARGET],
        Suite::Ogg => &[&OGG_TARGET],
        Suite::Bitstream => &[&BITSTREAM_TARGET],
    };

    for target in targets {
        run_target(root, &cargo, target, &jobs, &rustflags)?;
    }
    Ok(())
}

fn cargo_bin() -> OsString {
    util::env_nonempty("CARGO").unwrap_or_else(|| OsString::from("cargo"))
}

fn kani_installed(root: &Path, cargo: &OsString) -> bool {
    Command::new(cargo)
        .args(["kani", "--version"])
        .current_dir(root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn rustflags_with_allocator_api(existing: Option<&str>) -> String {
    match existing.map(str::trim).filter(|val| !val.is_empty()) {
        Some(prev) if prev.contains(ALLOCATOR_API_FLAG) => prev.to_string(),
        Some(prev) => format!("{prev} {ALLOCATOR_API_FLAG}"),
        None => ALLOCATOR_API_FLAG.to_string(),
    }
}

fn run_target(
    root: &Path,
    cargo: &OsString,
    target: &Target,
    jobs: &str,
    rustflags: &str,
) -> Result<(), Error> {
    let tool = format!("kani {}", target.label);
    eprintln!("xtask: {tool} (-j {jobs})");
    let mut child = Command::new(cargo)
        .args(target.args)
        .args(["--output-format", "terse", "-j", jobs])
        .env("RUSTFLAGS", rustflags)
        .current_dir(root)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|source| Error::Spawn { tool: tool.clone(), source })?;

    let mut unreached = false;
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            unreached |= has_unreached_cover(&line);
            println!("{line}");
        }
    }

    let status = child.wait().map_err(|source| Error::Spawn { tool: tool.clone(), source })?;
    if !status.success() {
        return Err(Error::Tool { tool, status, stderr: String::new() });
    }
    if unreached {
        return Err(Error::UnreachedCover(target.label.to_string()));
    }
    Ok(())
}

/// True when Kani reports an unsatisfied cover property, which Kani otherwise exits 0 on.
fn has_unreached_cover(line: &str) -> bool {
    let Some(counts) = line
        .trim()
        .strip_prefix("** ")
        .and_then(|rest| rest.split_once(" cover properties satisfied"))
    else {
        return false;
    };
    match counts.0.split_once(" of ") {
        Some((reached, total)) => reached != total,
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suite_names_parse_cleanly() {
        assert_eq!(Suite::parse("all"), Some(Suite::All));
        assert_eq!(Suite::parse("core"), Some(Suite::Core));
        assert_eq!(Suite::parse("bits"), Some(Suite::Bits));
        assert_eq!(Suite::parse("ebml"), Some(Suite::Ebml));
        assert_eq!(Suite::parse("boxes"), Some(Suite::Boxes));
        assert_eq!(Suite::parse("mpegts"), Some(Suite::Mpegts));
        assert_eq!(Suite::parse("ps"), Some(Suite::Ps));
        assert_eq!(Suite::parse("ogg"), Some(Suite::Ogg));
        assert_eq!(Suite::parse("bitstream"), Some(Suite::Bitstream));
        assert_eq!(Suite::parse("unknown"), None);
    }

    #[test]
    fn unreached_cover_lines_are_flagged() {
        assert!(!has_unreached_cover(" ** 2 of 2 cover properties satisfied"));
        assert!(!has_unreached_cover(" ** 0 of 12 failed (3 unreachable)"));
        assert!(!has_unreached_cover("VERIFICATION:- SUCCESSFUL"));
        assert!(has_unreached_cover(" ** 1 of 2 cover properties satisfied"));
        assert!(has_unreached_cover(" ** 0 of 1 cover properties satisfied"));
        assert!(has_unreached_cover(" ** 1 of 2 cover properties satisfied (1 unreachable)"));
    }

    #[test]
    fn rustflags_appends_allocator_api_without_duplicating() {
        assert_eq!(rustflags_with_allocator_api(None), ALLOCATOR_API_FLAG);
        assert_eq!(rustflags_with_allocator_api(Some("   ")), ALLOCATOR_API_FLAG);
        assert_eq!(
            rustflags_with_allocator_api(Some("-C opt-level=2")),
            format!("-C opt-level=2 {ALLOCATOR_API_FLAG}")
        );
        assert_eq!(rustflags_with_allocator_api(Some(ALLOCATOR_API_FLAG)), ALLOCATOR_API_FLAG);
    }
}
