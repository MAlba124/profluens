//! Which program of a transport stream is played, told from the head alone, so the demuxer and an
//! opener that read the same head agree.

use super::{PIECE, PROGRAMS_MAX, limits};
use crate::mpegts::{
    Config, ConfigError, Demux, Encryption, Limits, Media, Program, StreamInfo, media_of,
};

/// What the head says of a program's sound and pictures.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Play {
    /// Some of it came in the clear.
    Clear,
    /// Some of it has not come yet, none in the clear.
    Unknown,
    Scrambled,
    /// It has none that is not encrypted.
    Nothing,
}

/// Reads a head for the program to play. That is the first mapped one with clear sound or
/// pictures, else the first mapped one with any, else the first mapped.
pub struct Pick {
    demux: Demux,
    /// The first program mapped, kept past a PAT that drops it.
    first: Option<u16>,
    found: Option<u16>,
    fed: usize,
}

impl Pick {
    pub fn new() -> Result<Pick, ConfigError> {
        let limits = Limits {
            max_programs: PROGRAMS_MAX,
            max_pes_pids: 1,
            pes_reserve_bytes: 0,
            ..limits()
        };
        let demux = Demux::new(Config { limits, select_all: false })?;
        Ok(Pick { demux, first: None, found: None, fed: 0 })
    }

    /// The next bytes of the head, the program once told. It is judged at every [`PIECE`] of the
    /// file, so how the head is cut does not matter and a longer one tells the same.
    pub fn push(&mut self, mut head: &[u8]) -> Option<u16> {
        while self.found.is_none() && !head.is_empty() {
            let piece = PIECE - self.fed % PIECE;
            let (now, rest) = head.split_at(piece.min(head.len()));
            self.read(now);
            head = rest;
            if self.fed.is_multiple_of(PIECE) {
                self.found = self.judge(false);
            }
        }
        self.found
    }

    /// The program of a head that ends here, `None` when it maps none.
    pub fn finish(mut self) -> Option<u16> {
        if self.found.is_none() {
            self.demux.finish();
            self.read(&[]);
        }
        self.found.or_else(|| self.judge(true)).or(self.first)
    }

    fn read(&mut self, mut piece: &[u8]) {
        self.fed += piece.len();
        while let Some(event) = self.demux.poll(&mut piece) {
            if let crate::mpegts::Event::Pmt { program, .. } = event {
                self.first.get_or_insert(program.number);
            }
        }
    }

    fn judge(&self, end: bool) -> Option<u16> {
        let mut best: [Option<&Program>; 4] = [None; 4];
        let mut unmapped = false;
        for program in self.demux.programs() {
            if !program.mapped {
                unmapped = true;
                continue;
            }
            let slot = &mut best[self.play(program) as usize];
            if slot.is_none_or(|other| program.nth < other.nth) {
                *slot = Some(program);
            }
        }
        let [clear, unknown, scrambled, nothing] = best;
        // One mapped ahead of the clear one may still turn out clear.
        let sure = match (clear, unknown) {
            (Some(clear), Some(unknown)) => clear.nth < unknown.nth,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => !unmapped && nothing.is_some() && scrambled.is_none(),
        };
        let any = clear.or(unknown).or(scrambled).or(nothing);
        any.filter(|_| end || sure).map(|program| program.number)
    }

    fn play(&self, program: &Program) -> Play {
        let (mut some, mut waits) = (false, false);
        for stream in self.demux.streams(program).iter().filter(|stream| playable(stream)) {
            match self.demux.scrambled(stream.pid) {
                Some(false) => return Play::Clear,
                Some(true) => some = true,
                None => waits = true,
            }
        }
        match (waits, some) {
            (true, _) => Play::Unknown,
            (false, true) => Play::Scrambled,
            (false, false) => Play::Nothing,
        }
    }
}

fn playable(stream: &StreamInfo) -> bool {
    matches!(media_of(stream.codec), Media::Video | Media::Audio)
        && stream.encryption == Encryption::None
}

/// The program of `head` to play, `None` when it maps none.
pub fn program_of(head: &[u8]) -> Option<u16> {
    let mut pick = Pick::new().ok()?;
    pick.push(head);
    pick.finish()
}
