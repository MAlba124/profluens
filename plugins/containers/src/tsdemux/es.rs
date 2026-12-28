//! The little read of elementary streams, the first Annex B slice or MPEG picture header.

pub use profluens_codec_parsers::adts::{ADTS_FRAME_MAX, Adts};
pub use profluens_codec_parsers::annexb::starts_with_key;
pub use profluens_codec_parsers::mpeg::{sequence_is_mpeg1, starts_intra};
