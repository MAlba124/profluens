// SPDX-FileCopyrightText: 2026 Marcus Hanestad <marlhan@proton.me>
// SPDX-License-Identifier: LGPL-2.1-or-later

//! profluens-subparse, text subtitle parsers, the flat `subtitle/cue-ir` cue and the `subparse`
//! element, plus `vttwrite`, cues to WebVTT segments.
//!
//! # License
//!
//! This crate is LGPL-2.1-or-later, the text is in its `LICENSE` file. Its parsers are ports of
//! the GStreamer subparse elements, changed since, with some of GLib's markup escaping. Each ported
//! file names its source and the authors of it. The rest of the profluens workspace is MIT.

// The one audited exception is `pod`, the record casts of the wire layouts.
#![deny(unsafe_code)]

pub mod autodetect;
pub mod cue;
pub mod element;
pub mod encoding;
pub mod format;
pub mod formats;
pub mod ir;
/// Outside semver, for profluens-text.
#[doc(hidden)]
pub mod pod;
pub mod ssastyle;
pub mod vttcss;
pub mod vttwrite;

pub use cue::{Cue, CueSettings, OutputFormat, ParseContext, ParseError};
pub use element::{CUE_SLOT, MAX_FILE, SubParse, SubParseError, document_ir};
pub use encoding::{Charset, Decoder};
pub use format::{Format, LineScanner, Parsed, SubtitleFormat, parse_with};
pub use ir::{CUE_IR_FAMILY, CueBuilder, CueIr};

use profluens_registry::{Elements, Registry};

pub static ELEMENTS: Elements = &[&element::DESC];

/// Register this crate's element for name-based construction.
pub fn register(registry: &mut Registry) {
    registry.register_all(ELEMENTS);
}
