use std::ops::Range;

pub const SAMPLE_THRESHOLD: u64 = 256 * 1024;
pub const SAMPLE_RANGE: u64 = 64 * 1024;

pub fn sample_ranges(size: u64) -> Option<[Range<u64>; 3]> {
    if size <= SAMPLE_THRESHOLD {
        return None;
    }
    let middle = ((size / 2 - SAMPLE_RANGE / 2) / 4096) * 4096;
    Some([
        0..SAMPLE_RANGE,
        middle..middle + SAMPLE_RANGE,
        size - SAMPLE_RANGE..size,
    ])
}

pub struct SampleHasher(blake3::Hasher);

impl SampleHasher {
    pub fn new(size: u64) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"diskdrift-sample/1");
        hasher.update(&size.to_le_bytes());
        Self(hasher)
    }

    pub fn update(&mut self, range_start: u64, bytes: &[u8]) {
        self.0.update(&range_start.to_le_bytes());
        self.0.update(bytes);
    }

    pub fn finish(self) -> [u8; 16] {
        let mut digest = [0; 16];
        digest.copy_from_slice(&self.0.finalize().as_bytes()[..16]);
        digest
    }
}

#[cfg(test)]
mod tests {
    use super::{SampleHasher, sample_ranges};

    #[test]
    fn sample_ranges_none_at_or_below_threshold() {
        assert_eq!(sample_ranges(256 * 1024), None);
        assert!(sample_ranges(256 * 1024 + 1).is_some());
    }

    #[test]
    fn sample_middle_is_4k_aligned() {
        let ranges = sample_ranges(1_000_000).unwrap();
        assert_eq!(ranges[1], 466_944..532_480);
        assert_eq!(ranges[2], 934_464..1_000_000);
    }

    #[test]
    fn sample_digest_depends_on_offset_and_size() {
        let mut first = SampleHasher::new(300_000);
        first.update(0, b"same");
        let mut second = SampleHasher::new(300_000);
        second.update(4, b"same");
        let mut third = SampleHasher::new(300_001);
        third.update(0, b"same");
        let first = first.finish();
        let second = second.finish();
        let third = third.finish();
        assert_ne!(first, second);
        assert_ne!(second, third);
    }
}
