use std::fmt;
use std::io;
use std::path::PathBuf;
use std::process::ExitStatus;

use crate::play_guards::GuardError;

#[derive(Debug)]
pub enum Error {
    Usage(String),
    Io { path: PathBuf, source: io::Error },
    Spawn { tool: String, source: io::Error },
    Tool { tool: String, status: ExitStatus, stderr: String },
    Missing(String),
    Parse(String),
    Guard(GuardError),
    UnreachedCover(String),
    Failed(usize),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Usage(msg) => write!(formatter, "{msg}"),
            Error::Io { path, source } => write!(formatter, "{}: {source}", path.display()),
            Error::Spawn { tool, source } => write!(formatter, "cannot run {tool}: {source}"),
            Error::Tool { tool, status, stderr } => {
                write!(formatter, "{tool} failed, {status}")?;
                if !stderr.is_empty() {
                    write!(formatter, "\n{stderr}")?;
                }
                Ok(())
            }
            Error::Missing(msg) => write!(formatter, "{msg}"),
            Error::Parse(msg) => write!(formatter, "unexpected tool output, {msg}"),
            Error::Guard(guard_error) => write!(formatter, "{guard_error}"),
            Error::UnreachedCover(suite) => {
                write!(formatter, "kani {suite} passed without reaching every cover property")
            }
            Error::Failed(count) => write!(formatter, "{count} fixtures failed"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } | Error::Spawn { source, .. } => Some(source),
            Error::Guard(guard_error) => Some(guard_error),
            _ => None,
        }
    }
}
