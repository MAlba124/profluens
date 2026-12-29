//! `samples <out>`, files of others fetched for the demuxer seeds and never committed.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::error::Error;
use crate::util;

const LIST: &str = include_str!("samples.txt");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sample<'a> {
    sha256: &'a str,
    dir: &'a str,
    url: &'a str,
}

impl<'a> Sample<'a> {
    fn name(&self) -> &'a str {
        self.url.rsplit('/').next().unwrap_or(self.url)
    }
}

fn parse(list: &str) -> Result<Vec<Sample<'_>>, Error> {
    let lines = list.lines().filter(|line| !line.is_empty() && !line.starts_with('#'));
    let sample = |line| {
        let mut words = str::split_whitespace(line);
        match (words.next(), words.next(), words.next(), words.next()) {
            (Some(sha256), Some(dir), Some(url), None) if sha256.len() == 64 => {
                Ok(Sample { sha256, dir, url })
            }
            _ => Err(Error::Parse(format!("samples.txt, {line}"))),
        }
    };
    lines.map(sample).collect()
}

fn sha256(path: &Path) -> Result<String, Error> {
    let said = util::capture("sha256sum", Command::new("sha256sum").arg("--").arg(path))?;
    Ok(String::from_utf8_lossy(&said).chars().take(64).collect())
}

/// The config of one curl for all of `wanted`, so they share a connection.
fn config(wanted: &[(Sample<'_>, PathBuf)]) -> String {
    let quoted = |path: &Path| path.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
    let each = |(sample, path): &(Sample<'_>, PathBuf)| {
        format!("url = \"{}\"\noutput = \"{}\"\n", sample.url, quoted(path))
    };
    wanted.iter().map(each).collect()
}

/// Fetches what is not there yet. A file that changed at its source is told and left out.
pub fn fetch(out: &Path) -> Result<(), Error> {
    let samples = parse(LIST)?;
    for dir in ["mkv", "mp4"] {
        util::mkdir_p(&out.join("raw").join(dir))?;
    }
    let mut wanted = Vec::new();
    for sample in &samples {
        let path = out.join("raw").join(sample.dir).join(format!("fate_{}", sample.name()));
        if !path.is_file() || sha256(&path)? != sample.sha256 {
            wanted.push((*sample, path));
        }
    }
    if !wanted.is_empty() {
        let list = out.join("raw/samples.curl");
        util::write(&list, config(&wanted).as_bytes())?;
        let mut curl = Command::new("curl");
        curl.args(["-sSfL", "--retry", "3", "--max-time", "120", "-K"]).arg(&list);
        // one file that fails is told below, with those that changed
        if let Err(error) = util::run_silent("curl", curl.stdin(Stdio::null())) {
            eprintln!("samples: {error}");
        }
    }
    let mut missing = 0;
    for (sample, path) in &wanted {
        let got = if path.is_file() { sha256(path)? } else { String::new() };
        if got != sample.sha256 {
            eprintln!("samples: {} left out, its sha256 is {got:?}", sample.url);
            missing += 1;
            if path.is_file() {
                std::fs::remove_file(path).map_err(|e| util::io_err(path, e))?;
            }
        }
    }
    println!("samples: {} files, {missing} left out", samples.len() - missing);
    if missing == 0 { Ok(()) } else { Err(Error::Failed(missing)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_parses_and_names_no_file_twice() -> Result<(), Error> {
        let samples = parse(LIST)?;
        let mut names: Vec<_> = samples.iter().map(|s| (s.dir, s.name())).collect();
        names.sort_unstable();
        names.dedup();
        assert!(names.len() == samples.len() && names.len() > 50);
        assert!(samples.iter().all(|s| matches!(s.dir, "mkv" | "mp4")));
        Ok(())
    }

    #[test]
    fn one_config_names_each_url_and_its_file() {
        let sample = Sample { sha256: "", dir: "mkv", url: "https://host/a.mkv" };
        let wanted = [(sample, PathBuf::from("/o/a\"b.mkv")), (sample, PathBuf::from("/o/c"))];
        let one = "url = \"https://host/a.mkv\"\noutput = \"/o/a\\\"b.mkv\"\n";
        let other = "url = \"https://host/a.mkv\"\noutput = \"/o/c\"\n";
        assert_eq!(config(&wanted), format!("{one}{other}"));
    }

    #[test]
    fn a_line_short_of_a_url_is_refused() {
        assert!(parse("abc mkv").is_err());
        assert!(parse("# a comment\n\n").is_ok_and(|samples| samples.is_empty()));
    }
}
