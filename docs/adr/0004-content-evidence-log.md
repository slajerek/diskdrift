# ADR 0004: Content-hash evidence log (DDH1)

- Status: **accepted** (2026-11-26)
- Related decisions: ADR 0001, ADR 0002, ADR 0003

## Context

Duplicate verification needs durable observations without tying them to a
snapshot. DDH1 is one append-only log per registered disk,
`<store>/hashes/<disk-id>.ddh`, keyed by file identity: volume identity,
file-ID scheme/scope/value, logical size, mtime with precision, and optional
birth time. An entry can therefore apply to any snapshot record of that disk
which matches exactly on `VolumeKey`, scheme, scope, file ID, and size, compares
mtime at their common `TimestampResolution`, and compares birth time only when
both sides know it. Snapshot removal never removes evidence; hardlink aliases
reuse it. Evidence records content observed at a live-file verification time,
never content at scan time.

## Layout

DDH1 format version 1 has an immutable checksummed header followed by
independently framed append blocks. Fixed-width integers and CRC32 values are
little-endian. `UVar` is minimal unsigned LEB128 as emitted by
`diskdrift_core::record::put_varint`; decoders reject overlong, overflowing, or
non-minimal encodings. A signed delta is `UVar(zigzag(i64))`, using the core
`zigzag`/`unzigzag` functions. CRC32 is CRC-32/ISO-HDLC as calculated by
`crc32fast::hash`.

- **Header:** `DDH1` (4 ASCII bytes), u16 version 1, `UVar` disk-ID byte length,
  UTF-8 disk-ID bytes, u8 kind count = 2, two kind rows, then a u32 header
  CRC32. A kind row is u8 ID, `UVar` byte length plus UTF-8 name,
  `UVar` byte length plus ASCII algorithm, and `UVar` byte length plus parameter
  bytes. Version 1 requires exactly these ID-sorted rows:

  | ID | Name | Algorithm | Parameter bytes |
  | ---: | --- | --- | --- |
  | 1 | `sample/1` | `BLAKE3-128` | u8 parameter version 1; `UVar` domain length and ASCII `diskdrift-sample/1`; u64 threshold 262144; u32 range size 65536; u32 middle alignment 4096; u8 range count 3; u8 digest bytes 16 |
  | 2 | `full/1` | `BLAKE3-256` | u8 parameter version 1; u8 digest bytes 32 |

  The header CRC32 immediately follows the kind table and covers every prior
  header byte, from `DDH1` through the final parameter byte, excluding itself.
  A header version other than 1 is unsupported, not corrupt: a reader preserves
  the bytes and refuses reads and writes until a compatible reader or migration
  is available.
- **Block:** `DDHB` (4 ASCII bytes), u16 block version 1, u32 header length,
  u32 payload length, u16 entry count, `base_time` i64, u16 volume count, then
  that many volume rows, u32 header CRC32, payload, u32 payload CRC32, trailer
  `DDHE` (4 ASCII bytes). A volume row is `UVar` byte length followed by opaque
  canonical `VolumeKey` bytes, which include the platform, identity strength,
  native-encoding tag, and lossless identity bytes. Header length counts from
  `DDHB` through and including its CRC32. Its CRC32 covers those header bytes
  except the CRC32 field; the payload CRC32 covers only the payload bytes.
  `base_time` is Unix-epoch seconds and is the minimum mtime whole-second value
  in the block. A block's total framed length, including all fields and `DDHE`,
  is at most 1 MiB; its entry count is 1 through 16,384. A declared header or
  payload length, total framed length, or entry count outside these limits is
  `ImpossibleLength` and stops recovery at the prior valid block.
  A block version other than 1 is `UnknownVersion`: readers keep the valid
  prefix but preserve the unknown block and refuse writes, including repair,
  until a compatible reader or migration is available.
- **Entry fields, in order:**
  1. flags byte:
     - bits 0-1: kind index (0 is invalid; `sample/1` = 1, `full/1` = 2);
     - bit 2: birth time present;
     - bits 3-5: `TimestampResolution` code: 0 unknown, 1 seconds,
       2 milliseconds, 3 microseconds, 4 nanoseconds; 5-7 are invalid;
     - bit 6: high file-ID half present;
     - bit 7: `resolves_conflict`;
  2. volume index (varint);
  3. scheme and scope byte: low four bits are file-ID scheme (0
     `PosixInode64`, 1 `WindowsFileId128`, 2 `Unavailable`); bits 4-5 are scope
     (0 `Volume`, 1 `Filesystem`, 2 `Global`); bits 6-7 are zero. An evidence
     key never uses `Unavailable`.
  4. file-ID low (varint), then file-ID high (varint, only when flagged);
  5. size (varint);
  6. mtime as a zigzag delta from `base_time`, then nanoseconds (varint);
  7. birth time the same way, only when flagged;
  8. `contentObservedAt` as a zigzag delta from `base_time` in seconds;
  9. digest: 16 B or 32 B.

The nanoseconds field is 0 through 999,999,999. `sample/1` hashes its domain
tag, size as u64 little-endian, then each range's offset as u64 little-endian
and bytes: start `[0, 64 KiB)`, middle starting at
`floor((size / 2 - 32 KiB) / 4 KiB) * 4 KiB`, and end `[size - 64 KiB, size)`;
it truncates BLAKE3 to 16 B. `full/1` is the 32 B BLAKE3-256 digest of the
whole file. Only files larger than the 262144-byte sample threshold use
`sample/1`. A later incompatible layout requires a new DDH version; a changed
sample geometry is a new kind such as `sample/2`.

The volume index must be less than the block's volume count. An out-of-range
index is an invalid entry: the reader stops before yielding it and never builds
an identity key from it.

## Fault Matrix

| Case | Reader result | Writer repair |
| --- | --- | --- |
| Truncated header | Empty, damaged log | Atomically replace the header and publish new entries. |
| Bad header CRC | Empty, damaged log | Atomically replace the header and publish new entries. |
| Wrong disk ID | Empty, damaged log | Atomically replace the mismatched header and publish new entries for the requested disk. |
| Impossible block length (including an out-of-bounds declared count) | Valid-prefix entries; `ImpossibleLength` recovery stop | Under the writer lock, truncate to the valid end, fsync, then append. |
| Unknown block version | Valid-prefix entries; `UnknownVersion` stop, unsupported rather than damaged | Preserve every byte and refuse writes, including repair, until a compatible reader or migration is available. |
| Bad block CRC | Valid-prefix entries, damaged tail | Under the writer lock, truncate to the valid end, fsync, then append. |
| Bad payload CRC | Valid-prefix entries, damaged tail | Under the writer lock, truncate to the valid end, fsync, then append. |
| Missing trailer | Valid-prefix entries, damaged tail | Under the writer lock, truncate to the valid end, fsync, then append. |
| Truncated block | Valid-prefix entries, damaged tail | Under the writer lock, truncate to the valid end, fsync, then append. |
| Entry count mismatch (parsed count differs from declared count) | Valid-prefix entries; `CountMismatch` recovery stop | Under the writer lock, truncate to the valid end, fsync, then append. |
| Volume index outside the block volume table | Valid-prefix entries; `InvalidVolumeIndex` recovery stop; no identity key for the invalid entry | Under the writer lock, truncate to the valid end, fsync, then append. |
| Unknown kind | Valid-prefix entries, damaged tail | Under the writer lock, truncate to the valid end, fsync, then append. |
| Two different digests of one kind for one identity key | `Conflict` for that kind/key; the other kind remains usable | Keep both entries; only a fresh observation of that kind with `resolves_conflict` restores its usable newest value. Sample and full evidence otherwise coexist normally. |
| ENOSPC during append | Previously durable blocks remain readable; incomplete tail is ignored | Return the publication failure; a later append truncates any invalid tail before retrying. |
| Crash between write and fsync | Valid checksummed prefix only; unwritten or unflushed evidence is never assumed durable | On the next append, truncate any invalid tail to the valid end, fsync, then append. |
| Crash during atomic replace | Either the old file or the fully written replacement is visible, never a partial replacement | Retry the atomic replacement when publication resumes; a failed replacement leaves the old file untouched. |

Readers stop at the first invalid or truncated block, including an invalid
entry such as an out-of-range volume index, and at an unknown block version.
`snapshots verify` reports `hash evidence damaged` separately and does not mark
canonical snapshot data as damaged; unsupported versions are reported without
modifying their bytes.

## Lifecycle

- `disks forget` removes the disk's log after the registry commit. Snapshot
  removal does not touch it.
- Under the short store writer lock, a DDH-aware writer removes orphan logs for
  unregistered disks. Older builds ignore the optional `hashes/` directory.
- `snapshots compact` rewrites each log atomically, retaining only entries whose
  identity keys match regular-file records in that disk's newest snapshot. It
  reports entries and bytes dropped; evidence only useful to older snapshots is
  deliberately discarded.
- Size reporting shows allocated evidence bytes per disk separately from
  snapshots and other store data.

## Budgets

The budget is an amortized allocated-byte measurement, including framing: under
realistic size-descending, one-second publication with a mix of single-entry
and 64-entry frames, the mean is at most 96 B per full entry and 80 B per
sample entry. These are not hard per-entry maxima. Expected logical encoding
sizes for an APFS inode file ID are about 60 B per full entry and 44 B per
sample entry. Measurements report per-entry bytes and per-frame overhead.

## Measurements

| Measurement | Result |
| --- | --- |
| Mixed 3 M discovery | 1.156 s; 1,892 MB peak RSS |
| One-group 3 M discovery | 1.362 s; 2,649 MB peak RSS |
| Mixed 10 M discovery | 5.464 s; 6,098 MB peak RSS |
| Paused-worker 3 M scan interference | 1.246 s versus 1.156 s baseline (+7.7%); 1,882 MB peak RSS |
| DDH1 realistic cadence, 3 M full entries | 51.53 allocated B/entry; 92,308 frames; 84.00 logical B per additional frame |
| DDH1 realistic cadence, 3 M sample entries | 35.53 allocated B/entry; 92,308 frames; 84.00 logical B per additional frame |
| DDH1 append/index/join | 0.636 s append; 1.229 s index; 20.188 s join for 3 M keys |
| DDH1 compaction, 6 M entries | 3 M retained and 3 M dropped in 1.848 s |
| Real-tree sample pass (`~/Music`) | 4,813 eligible; 4,488 eliminated (93.25%); 946 MB sampled |
| BLAKE3 reference throughput | 1 GiB at 1,588 MiB/s |

The complete chronological rows are in
`docs/benchmarks/2026-11-16-duplicates-results.jsonl`; later rows supersede the
earlier blocked prototypes. The full/sample footprint budgets (96/80 B) pass.
Discovery wall time passes. The 3 M RSS figures exceed the nominal 256 MB
budget on this machine and are accepted as machine-specific exceptions for
M2.5; the fixed-width design still measures approximately 32 B per candidate
member, with allocator, sort and synthetic-fixture pages accounting for the
reported process RSS. The 10 M row is retained to make that scaling visible.
The paused-worker result is below the existing 20% regression threshold.

## Acceptance

DDH1 v1 and the M2.5 duplicate workflow are accepted. The implementation keeps
canonical snapshots independent from optional evidence, validates live identity
before and after every content read, serializes reads through one verification
lease, reports unpublished observations as non-durable, and exercises damaged,
disk-full, conflict, merge, compaction, cloud-policy, CLI/TUI and terminal
restoration paths in the workspace and smoke suites.
