//! Takes damage for a failure of the run. A demuxer that steps over some warns on the bus
//! and the run ends well, with less written than the file states.

use std::fmt;

use profluens_core::bus::{Bus, BusMessage};
use profluens_core::error::Error;

#[derive(Debug)]
pub enum RunError {
    Pipeline(Error),
    /// An element warned `count` times, each told on stderr.
    Damaged {
        count: usize,
    },
}

impl fmt::Display for RunError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunError::Pipeline(error) => write!(out, "the run failed, {error}"),
            RunError::Damaged { count } => {
                write!(out, "the input is damaged, {count} warnings, some of it is left out")
            }
        }
    }
}

impl std::error::Error for RunError {}

/// What came of a run that ended with `ran`, what its elements warned of told.
pub fn outcome(ran: Result<(), Error>, bus: &Bus) -> Result<(), RunError> {
    let mut count = 0;
    while let Some(message) = bus.try_recv() {
        if let BusMessage::Warning { error: error @ Error::ElementFailed { .. }, .. } = message {
            eprintln!("warning, {error}");
            count += 1;
        }
    }
    ran.map_err(RunError::Pipeline)?;
    if count == 0 { Ok(()) } else { Err(RunError::Damaged { count }) }
}
