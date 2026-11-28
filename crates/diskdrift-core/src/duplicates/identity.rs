use crate::native::NativePath;
use crate::record::{
    EntryFields, FileId, FileIdScheme, FileIdScope, Kind, Record, TimestampResolution,
};
use std::hash::{DefaultHasher, Hasher};

/// Canonical, lossless identity for a volume eligible for content evidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeKey(pub Vec<u8>);

impl VolumeKey {
    /// Encodes a strong volume descriptor without passing display text through
    /// the identity path. Weak and unknown identities are not usable keys.
    pub fn from_descriptor(
        platform: &str,
        identity_strength: &str,
        identity: &NativePath,
    ) -> Option<Self> {
        if !matches!(identity_strength, "uuid" | "serial") {
            return None;
        }

        let (encoding, identity) = match identity {
            NativePath::Unix(bytes) => (0, bytes.clone()),
            NativePath::Windows(words) => (
                1,
                words.iter().flat_map(|word| word.to_le_bytes()).collect(),
            ),
        };
        let mut bytes = Vec::new();
        append_length_prefixed(&mut bytes, platform.as_bytes())?;
        append_length_prefixed(&mut bytes, identity_strength.as_bytes())?;
        bytes.push(encoding);
        append_length_prefixed(&mut bytes, &identity)?;
        Some(Self(bytes))
    }
}

/// Metadata that binds saved hash evidence to a scanned file object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityKey {
    pub volume: VolumeKey,
    pub scheme: FileIdScheme,
    pub scope: FileIdScope,
    pub file_id: FileId,
    pub size: u64,
    pub mtime: i64,
    pub mtime_nanos: u32,
    pub precision: TimestampResolution,
    pub btime: Option<(i64, u32)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsupported {
    NotRegular,
    NoSize,
    NoMtime,
    NoFileId,
}

impl IdentityKey {
    pub fn from_record(rec: &Record, volume: &VolumeKey) -> Result<Self, Unsupported> {
        if !rec.available.contains(EntryFields::KIND) || rec.kind != Kind::File {
            return Err(Unsupported::NotRegular);
        }
        if !rec.available.contains(EntryFields::LOGICAL_SIZE) {
            return Err(Unsupported::NoSize);
        }
        if !rec.available.contains(EntryFields::MTIME) {
            return Err(Unsupported::NoMtime);
        }
        if !rec.available.contains(EntryFields::FILE_ID)
            || rec.file_id == FileId::ZERO
            || rec.file_id_scheme == FileIdScheme::Unavailable
        {
            return Err(Unsupported::NoFileId);
        }

        Ok(Self {
            volume: volume.clone(),
            scheme: rec.file_id_scheme,
            scope: rec.file_id_scope,
            file_id: rec.file_id,
            size: rec.size,
            mtime: rec.mtime,
            mtime_nanos: if rec.available.contains(EntryFields::MTIME_NANOS) {
                rec.mtime_nanos
            } else {
                0
            },
            precision: if rec.available.contains(EntryFields::MTIME_NANOS) {
                rec.timestamp_resolution
            } else {
                TimestampResolution::Seconds
            },
            btime: rec.available.contains(EntryFields::BIRTH_TIME).then_some((
                rec.btime,
                if rec.available.contains(EntryFields::BIRTH_TIME_NANOS) {
                    rec.btime_nanos
                } else {
                    0
                },
            )),
        })
    }

    pub fn matches(&self, other: &Self) -> bool {
        self.volume == other.volume
            && self.scheme == other.scheme
            && self.scope == other.scope
            && self.file_id == other.file_id
            && self.size == other.size
            && timestamps_match(
                (self.mtime, self.mtime_nanos),
                self.precision,
                (other.mtime, other.mtime_nanos),
                other.precision,
            )
            && match (self.btime, other.btime) {
                (Some(left), Some(right)) => {
                    timestamps_match(left, self.precision, right, other.precision)
                }
                _ => true,
            }
    }

    pub fn bucket(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        hasher.write(&self.volume.0);
        hasher.write_u8(scheme_code(self.scheme));
        hasher.write_u8(scope_code(self.scope));
        hasher.write_u64(self.file_id.low);
        hasher.write_u64(self.file_id.high);
        hasher.write_u64(self.size);
        hasher.finish()
    }

    pub fn retention_hash(&self) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        fnv1a(&mut hash, &self.volume.0);
        fnv1a(
            &mut hash,
            &[scheme_code(self.scheme), scope_code(self.scope)],
        );
        fnv1a(&mut hash, &self.file_id.to_le_bytes());
        fnv1a(&mut hash, &self.size.to_le_bytes());
        fnv1a(&mut hash, &self.mtime.to_le_bytes());
        hash
    }
}

fn append_length_prefixed(out: &mut Vec<u8>, value: &[u8]) -> Option<()> {
    out.extend_from_slice(&u32::try_from(value.len()).ok()?.to_le_bytes());
    out.extend_from_slice(value);
    Some(())
}

fn timestamps_match(
    left: (i64, u32),
    left_precision: TimestampResolution,
    right: (i64, u32),
    right_precision: TimestampResolution,
) -> bool {
    let precision = left_precision.common(right_precision);
    left.0 == right.0
        && precision.quantize(left.1 as i64, left_precision)
            == precision.quantize(right.1 as i64, right_precision)
}

fn scheme_code(scheme: FileIdScheme) -> u8 {
    match scheme {
        FileIdScheme::PosixInode64 => 0,
        FileIdScheme::WindowsFileId128 => 1,
        FileIdScheme::Unavailable => 2,
    }
}

fn scope_code(scope: FileIdScope) -> u8 {
    match scope {
        FileIdScope::Volume => 0,
        FileIdScope::Filesystem => 1,
        FileIdScope::Global => 2,
    }
}

fn fnv1a(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(1_099_511_628_211);
    }
}

#[cfg(test)]
mod tests {
    use super::{IdentityKey, Unsupported, VolumeKey};
    use crate::native::NativePath;
    use crate::record::{EntryFields, FileIdScheme, Kind, TimestampResolution, flags};

    fn volume() -> VolumeKey {
        VolumeKey::from_descriptor(
            "macos",
            "uuid",
            &NativePath::unix(b"12345678-1234-1234-1234-123456789abc".to_vec()),
        )
        .unwrap()
    }

    fn record() -> crate::record::Record {
        crate::testutil::records(&[("file", Kind::File, 42)])
            .into_iter()
            .next()
            .unwrap()
    }

    #[test]
    fn regular_file_with_all_fields_gives_key() {
        let mut rec = record();
        rec.mtime_nanos = 123_456_789;
        rec.timestamp_resolution = TimestampResolution::Nanoseconds;
        rec.btime = 999;
        rec.btime_nanos = 123;
        rec.available = rec
            .available
            .union(EntryFields::MTIME_NANOS)
            .union(EntryFields::BIRTH_TIME)
            .union(EntryFields::BIRTH_TIME_NANOS);

        let key = IdentityKey::from_record(&rec, &volume()).unwrap();

        assert_eq!(key.volume, volume());
        assert_eq!(key.scheme, rec.file_id_scheme);
        assert_eq!(key.scope, rec.file_id_scope);
        assert_eq!(key.file_id, rec.file_id);
        assert_eq!(key.size, rec.size);
        assert_eq!(key.mtime, rec.mtime);
        assert_eq!(key.mtime_nanos, rec.mtime_nanos);
        assert_eq!(key.precision, rec.timestamp_resolution);
        assert_eq!(key.btime, Some((rec.btime, rec.btime_nanos)));
    }

    #[test]
    fn missing_fields_are_unsupported() {
        let rec = record();

        let mut no_size = rec.clone();
        no_size.available.0 &= !EntryFields::LOGICAL_SIZE.0;
        assert_eq!(
            IdentityKey::from_record(&no_size, &volume()),
            Err(Unsupported::NoSize)
        );

        let mut no_mtime = rec.clone();
        no_mtime.available.0 &= !EntryFields::MTIME.0;
        assert_eq!(
            IdentityKey::from_record(&no_mtime, &volume()),
            Err(Unsupported::NoMtime)
        );

        let mut unavailable_scheme = rec.clone();
        unavailable_scheme.file_id_scheme = FileIdScheme::Unavailable;
        assert_eq!(
            IdentityKey::from_record(&unavailable_scheme, &volume()),
            Err(Unsupported::NoFileId)
        );

        let mut no_file_id = rec.clone();
        no_file_id.available.0 &= !EntryFields::FILE_ID.0;
        assert_eq!(
            IdentityKey::from_record(&no_file_id, &volume()),
            Err(Unsupported::NoFileId)
        );

        let mut directory = rec;
        directory.kind = Kind::Dir;
        assert_eq!(
            IdentityKey::from_record(&directory, &volume()),
            Err(Unsupported::NotRegular)
        );
    }

    #[test]
    fn unobserved_kind_is_not_regular() {
        let mut rec = record();
        rec.available.0 &= !EntryFields::KIND.0;
        rec.flags |= flags::STAT_ERROR;

        assert_eq!(
            IdentityKey::from_record(&rec, &volume()),
            Err(Unsupported::NotRegular)
        );
    }

    #[test]
    fn unobserved_nanos_are_normalized_before_matching() {
        let mut first = record();
        first.timestamp_resolution = TimestampResolution::Nanoseconds;
        first.mtime_nanos = 123_456_789;
        first.btime = 100;
        first.btime_nanos = 987_654_321;
        first.available = first.available.union(EntryFields::BIRTH_TIME);

        let mut second = first.clone();
        second.mtime_nanos = 222_222_222;
        second.btime_nanos = 111_111_111;

        let first = IdentityKey::from_record(&first, &volume()).unwrap();
        let second = IdentityKey::from_record(&second, &volume()).unwrap();

        assert_eq!(first.precision, TimestampResolution::Seconds);
        assert_eq!(first.mtime_nanos, 0);
        assert_eq!(first.btime, Some((100, 0)));
        assert_eq!(second.mtime_nanos, 0);
        assert_eq!(second.btime, Some((100, 0)));
        assert!(first.matches(&second));
    }

    #[test]
    fn mtime_compares_at_common_precision() {
        let mut seconds = IdentityKey::from_record(&record(), &volume()).unwrap();
        seconds.precision = TimestampResolution::Seconds;
        seconds.mtime_nanos = 0;

        let mut nanoseconds = seconds.clone();
        nanoseconds.precision = TimestampResolution::Nanoseconds;
        nanoseconds.mtime_nanos = 123_456_789;

        assert!(seconds.matches(&nanoseconds));
        nanoseconds.mtime += 1;
        assert!(!seconds.matches(&nanoseconds));
    }

    #[test]
    fn birth_time_compared_only_when_both_known() {
        let mut known = IdentityKey::from_record(&record(), &volume()).unwrap();
        known.btime = Some((100, 0));
        let mut unknown = known.clone();
        unknown.btime = None;

        assert!(known.matches(&unknown));
        unknown.btime = Some((101, 0));
        assert!(!known.matches(&unknown));
    }

    #[test]
    fn bucket_ignores_times() {
        let first = IdentityKey::from_record(&record(), &volume()).unwrap();
        let mut second = first.clone();
        second.mtime += 1;
        second.mtime_nanos = 123;
        second.btime = Some((100, 456));

        assert_eq!(first.bucket(), second.bucket());
    }

    #[test]
    fn volume_key_tags_platform_strength_and_native_encoding() {
        let unix = VolumeKey::from_descriptor("macos", "uuid", &NativePath::unix(b"same".to_vec()))
            .unwrap();
        let other_platform =
            VolumeKey::from_descriptor("linux", "uuid", &NativePath::unix(b"same".to_vec()))
                .unwrap();
        let other_strength =
            VolumeKey::from_descriptor("macos", "serial", &NativePath::unix(b"same".to_vec()))
                .unwrap();
        let windows =
            VolumeKey::from_descriptor("macos", "uuid", &NativePath::windows(vec![0x6163, 0x656d]))
                .unwrap();

        assert_ne!(unix, other_platform);
        assert_ne!(unix, other_strength);
        assert_ne!(unix, windows);
        assert!(
            VolumeKey::from_descriptor("macos", "weak", &NativePath::unix(b"same".to_vec()))
                .is_none()
        );
        assert!(
            VolumeKey::from_descriptor("macos", "unknown", &NativePath::unix(b"same".to_vec()))
                .is_none()
        );
    }

    #[test]
    fn retention_hash_preserves_match_semantics() {
        let mut seconds = IdentityKey::from_record(&record(), &volume()).unwrap();
        seconds.precision = TimestampResolution::Seconds;
        seconds.mtime_nanos = 0;

        let mut nanoseconds = seconds.clone();
        nanoseconds.precision = TimestampResolution::Nanoseconds;
        nanoseconds.mtime_nanos = 123_456_789;
        nanoseconds.btime = Some((999, 123));

        assert!(seconds.matches(&nanoseconds));
        assert_eq!(seconds.retention_hash(), nanoseconds.retention_hash());
        nanoseconds.mtime += 1;
        assert_ne!(seconds.retention_hash(), nanoseconds.retention_hash());
    }

    #[test]
    fn different_volume_or_size_never_matches() {
        let first = IdentityKey::from_record(&record(), &volume()).unwrap();

        let mut other_volume = first.clone();
        other_volume.volume =
            VolumeKey::from_descriptor("macos", "uuid", &NativePath::unix(b"different".to_vec()))
                .unwrap();
        assert!(!first.matches(&other_volume));

        let mut other_size = first.clone();
        other_size.size += 1;
        assert!(!first.matches(&other_size));
    }
}
