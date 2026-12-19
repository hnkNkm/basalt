//! Embedded JDIC v1 dictionary for canonical kana→kanji conversion.
//!
//! Only the kernel-side canonical editor (compiled into `kcore`) embeds the
//! asset; user `edit` includes the same file itself. `common` contains the
//! pure decoder/lookup helpers.
pub const JDICT: &[u8] = include_bytes!("../../assets/jdict.bin");
