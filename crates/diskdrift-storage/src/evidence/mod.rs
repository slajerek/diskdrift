pub mod codec;
pub mod log;

pub use codec::{
    BlockReader, BlockReaderError, BlockTooLarge, Decoded, EntryError, EntryLocator, EvidenceEntry,
    Header, HeaderError, LogTooLarge, StopReason, decode_blocks, decode_entry, decode_header,
    encode_block, encode_header, encoded_block_len,
};
pub use log::{
    CompactionStats, EvidenceIndex, EvidenceLog, EvidenceWriterSession, LogHealth, Lookup, append,
    compact, merge,
};
