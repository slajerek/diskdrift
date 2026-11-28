# ADR 0003: Portable records, paths and store version 4

- Status: **accepted; wire layout frozen** (2026-10-31). DDS2 schema 1 is
  released with store v4; future incompatible layouts require a new schema.
- Scope: the portable record/store contract used by baseline and later Linux
  and Windows diagnostics.
- Related decisions: ADR 0001 (binary reverse-delta store) and ADR 0002 (disk
  registry and lineage).

## Context

The repository already separates core algorithms, platform integration,
diagnostics, storage, application services, CLI and TUI. Its canonical record
stream and reverse-delta store are suitable for all supported systems.

The contracts crossing those boundaries are not portable. Names and paths are
Unix bytes joined with `/`; file identity is a Unix `(dev, ino)` shape;
missing record fields are sometimes represented by zero; mount, filesystem,
volume and capacity identity are conflated; and storage uses POSIX positional
I/O, permissions, locking and rename durability directly. Windows cannot be
added losslessly with local `cfg` blocks, while Linux bind mounts, overlay and
shared-storage stacks already expose semantic errors in the current model.

The format decision must precede broad Linux and Windows diagnostics. Adding
platform modules first would either lose data or require a second breaking
format change after users have accumulated cross-platform history.

## Decision

### Keep the architecture, replace the cross-platform contract

Keep the seven crate boundaries, bounded walker, canonical streams,
diff/delta/top/browse algorithms, shared app services and concrete binary
store. Platform selection remains static at compile time. Do not add a plugin
system or a trait over the whole application.

Use lossless tagged native names and roots:

- macOS and Linux names are arbitrary byte strings;
- Windows names are arbitrary UTF-16 code-unit sequences, including unpaired
  surrogates;
- roots distinguish POSIX, drive, UNC and volume-GUID forms; and
- canonical order is component-wise, parent first, with no normalization, case
  folding or locale: Unix compares unsigned byte values; Windows compares
  numeric `u16` values, not their little-endian serialization bytes.

Core does not split or join persistent paths with a platform separator.
Conversion to `PathBuf` happens only in the adapter for the current host.
Search may build a normalized derived key, but exact identity remains native.
CLI/config/JSON serialization is an application-interface concern; it must
round-trip these exact values but is not part of the DDS2 wire format.

File identity is 128 bits and scoped by a volume/file-ID scheme. Hardlink
deduplication and definite move detection require a stable `(volume, file_id)`.
When identity is absent or weak, results report unknown hardlink coverage or a
probable move rather than silently asserting identity.

Records use compact availability bits for metadata fields. Snapshot/report
DTOs carry richer quality, reason, scope and provenance. An absent value is
never converted to observed zero. Mounts, filesystems/volumes, capacity
domains, pools/containers and managed stores are distinct graph nodes; shared
domains are related, not summed.

### Store v4, metadata v3 and DDS2

Introduce one format transition:

- `STORE_VERSION = 4`;
- `META_FORMAT_VERSION = 3`; and
- `DISKS_VERSION = 2`; and
- `DDS2` data files whose header records path encoding and record schema once
  per stream.

DDS2 retains compressed blocks, indexes, checksums, canonical order and
reverse-delta history. It adds encoding-aware names, field availability,
128-bit file IDs and schema-selected timestamp precision. Encoding is not
tagged on every record, protecting the footprint budget.

#### DDS2 envelope and schema registry

The fixed header is eight bytes:

| Byte(s) | Field | Schema-1 rule |
|---|---|---|
| 0..3 | magic | ASCII `DDS2` |
| 4 | file kind | `1` delta operations, `2` records; reject other values |
| 5 | path encoding | `1` Unix bytes, `2` raw UTF-16LE code units; reject `0` and unknown values |
| 6 | record schema | `1`; reject unknown schemas unless a later reader defines them |
| 7 | stream flags | `0`; schema 1 rejects every unknown/nonzero bit |

Record schema 1 contains depth, name length in encoding units, kind, record
flags, a `u16` availability bitset, logical and allocated size, mtime/btime
seconds and nanoseconds, file ID low/high, link count and volume index. Its
availability bits are:

| Bit | Field | Dependency |
|---:|---|---|
| 0 | kind | none |
| 1 | logical size | none |
| 2 | allocated size | none |
| 3 | mtime seconds | none |
| 4 | btime seconds | none |
| 5 | file ID | a valid volume descriptor |
| 6 | link count | none |
| 7 | mtime nanoseconds | bit 3 |
| 8 | btime nanoseconds | bit 4 |

Bits 9..15 are zero and rejected by a schema-1 reader. An unset bit makes its
compact payload semantically absent even when the stored value is zero. UTF-16
name lengths count code units and payloads are raw little-endian `u16`, not
Unicode scalar values.

The DDS1 28-byte `DDSE` trailer, its CRC coverage and block-index fields remain
unchanged. Block context and index `first_path` use the stream's path encoding.
All order checks and binary searches decode components and use unsigned-byte
ordering for Unix or numeric-`u16` ordering for Windows; they never compare
UTF-16LE payload bytes. Delta files use the same path encoding and record schema
as their lineage. A reader rejects a delta/base edge whose descriptors differ.

Schema-1 transforms and golden byte fixtures are enforced by
`dds2_golden.rs`. The 2026-10-31 macOS full release benchmark gate (one million
records, five trials) recorded DDS2 at 17,903,616 bytes versus DDS1 at
27,942,912 bytes, 54,296,576 bytes peak RSS versus 68,960,256 bytes, 478.04 ms
import versus 478.40 ms, and 199.02 ms read versus 176.05 ms. Those results
pass the 110% footprint/RSS and 115% time limits; native Windows evidence is
enforced by the portability workflow before release publication.
Future incompatible layouts receive a new record-schema number and never
reinterpret schema 1.

#### Snapshot size on real trees (2026-11-04)

The gate above uses synthetic records with whole-second timestamps. Real
trees are different: a scan of `~/Library/Developer` (491,518 entries)
stored 4.64 MB as DDS1 and 8.20 MB as DDS2, and the reporting user's
10.09M-entry snapshot is 140 MB as DDS2 against 94 MB re-encoded as DDS1.
Compressing every column on its own per block
(`benches/diskdrift-bench/examples/dds2_columns.rs`) attributes the
difference:

| column (B/entry) | `~/Library/Developer` | user snapshot |
|---|---:|---:|
| mtime nanoseconds (new) | 3.47 | 2.12 |
| btime nanoseconds (new) | 2.68 | 1.59 |
| allocated size (delta from the previous record instead of predicted from the size) | +0.42 | +0.38 |
| availability bits (new) | 0.12 | 0.08 |
| link count packed with volume | +0.12 | 0.00 |
| everything else | ±0.1 | ±0.05 |

About 85 % of the growth is the sub-second timestamps. They are new data that
diff (modification at the common resolution) and move detection (birth time
at the common resolution) use, and they are near their entropy floor: 91 % of
modification times carry full nanoseconds (about 30 random bits); the
schema-1 transforms (mtime nanoseconds as a delta from the previous record,
btime nanoseconds relative to mtime nanoseconds) measured smaller than raw
values, combined 64-bit nanosecond deltas, deltas from the previous birth
time and power-of-ten scaling.

Two writer changes that need no format change took the rest that was safe to
take (the bytes a schema-1 reader decodes are unchanged):

- a records block is written as concatenated zstd frames, one for the header
  (context and column lengths) and one per non-empty column. Decompressing a
  block yields exactly the same raw bytes, since zstd decodes concatenated
  frames, so every reader, old builds included, reads both layouts; and
- a record without a link count repeats the previous record's link count in
  the packed column instead of zero. The reader ignores that payload.

Result: `~/Library/Developer` 8.20 → 7.76 MB (−5.4 %), user snapshot
139.7 → 134.0 MB (−4.1 %), the gate's synthetic DDS2 row 17.90 → 17.00 MB
(import 356 → 364 ms, read 102 → 99 ms, peak RSS unchanged). DDS2 stays about
1.4–1.7× DDS1 on real trees; that remainder is the nanosecond timestamps.
Predicting the allocated size from the logical size, as DDS1 does, would save
another 0.4 B/entry (2.5–3 %), but it changes a schema-1 transform. It needs
record schema 2 and a fence so that builds that know only schema 1 refuse such
a store as a whole rather than marking its snapshots damaged; it is deferred.

#### Metadata v3 volume table and registry v2

Metadata v3 contains an ordered volume table; each record's `vol: u16` indexes
it. Each descriptor stores:

- the index and platform;
- exact volume/filesystem identity and its strength;
- the file-ID scheme and scope;
- the mount key or alias evidence used during the scan;
- allocation semantics and sharing caveats;
- timestamp resolution; and
- field/capability provenance needed to interpret records.

At minimum the file-ID schemes are `posix_inode64`,
`windows_file_id128` and `unavailable`. DDS1 inode values migrate to
`posix_inode64` with `high = 0`; DDS2 macOS/Linux uses the same scheme when its
adapter supplies a Unix inode, so the first DDS1/DDS2 diff keeps definite move
and hardlink evidence when the volume scope also matches. Windows IDs use
`windows_file_id128`. An unresolved `vol` index is corruption, not unknown.

Registry v2 identities are platform-qualified and name their scheme, strength
and source. Mount aliases and last mount point use exact tagged native paths.
Windows uses volume GUID identity locally; Linux records filesystem UUID/device
evidence and namespace scope; macOS keeps ADR 0002 identity. Display strings
are never exact identity. Legacy weak or lossy identity is strengthened only
through the existing same/new/merge confirmation flow.

#### Volume tables across snapshots

A volume table is per snapshot. A new scan lists every volume mounted when
it starts plus the root's volume, because the walk stores each entry's index
and the table is fixed before the walk. Nothing is carried over from older
scans. Simulator runtimes, cryptex and Time Machine snapshot mounts, disk
images and USB sticks therefore make tables differ in length and order
between scans of one root.

Two snapshots relate their tables by volume identity, never by position
(`SnapshotMeta::volume_remap`):

- tables that name the same (index, platform, identity) at every slot map
  index to index; this is the rule every metadata-v3 delta was written under,
  and it stays exact for the repaired legacy tables that name the root twice;
- otherwise each volume maps to the slot of the other table with the same
  identity bytes: its own index when that slot matches, else the first match;
- legacy platform `unix` with `posix_inode64` is the same platform as a
  native POSIX platform with `posix_inode64` (DDS1 history was written by the
  same walker);
- an `unrecorded-legacy-volume-*` placeholder (legacy repair) matches nothing
  and conflicts with nothing. In tables that match index by index it still
  maps to itself: a delta between them was written by position and must
  decode that way, and records at one path compare as they are. Pairing
  files by ID across scans (moves) is separate: a comparison passes the
  newer table's placeholder slots to core (`DiffOptions::unpaired_volumes`,
  from `SnapshotMeta::unpaired_volumes`), and files there are never paired;
- a volume the other table does not list maps past the end of that table, so
  its records never equal, move-pair or hardlink-pair with a record of the
  other snapshot;
- the only fence is one identity naming volumes of different platforms.

Capabilities across differing tables: timestamps compare at the coarsest
resolution of any volume of either table, allocated deltas need every volume
of both tables to report allocation, and file IDs are comparable when every
matched pair has the same scheme and scope.

The remap is applied in storage, before core sees a stream. Comparisons map
the older stream into the newer table (`Store::records_compared_with`). A
reverse delta maps its base's records into its own table before the ops are
computed and again before they apply; the ops and every reconstructed record
carry the delta's own indexes, so reconstruction is exact. Such a delta's
metadata is written as **metadata-v4**: metadata-v3 plus this one rule. Only
deltas whose base table does not match by index get v4; everything else stays
v3, and existing stores need no migration. A delta across differing tables
that is still v3 was written under the index rule and is refused as before.
Builds that know only v3 reject a store holding v4 metadata as a whole rather
than reading such a delta with the wrong indexes.

**Compatibility consequence, stated plainly:** one metadata-v4 document
anywhere in a store makes every build that knows only metadata-v3 refuse the
whole store, not just that snapshot: no listing, no diff, no scan. It happens
as soon as one reverse delta is written across differing tables, which is the
normal case once volumes come and go between scans. There is no downgrade
path short of removing that snapshot (and its dependents) with a v4-aware
build. The legacy metadata repair therefore never writes metadata-v4: it
keeps legacy snapshots at metadata-v3, and leaves a chain whose tables
cannot agree index by index as it is.

#### DDS1 interpretation

DDS1 is decoded into the portable in-memory record before comparison. The
legacy mapping is fixed:

| DDS1 condition | Portable availability |
|---|---|
| `STAT_ERROR` set | kind, logical size, allocated size, mtime, btime, file ID and link count unavailable; stored zero/default payloads are ignored |
| no `STAT_ERROR` | kind, logical size, allocated size, mtime and link count observed |
| `btime == 0` | btime seconds and nanoseconds unavailable, because DDS1 defined zero as unknown |
| `btime != 0` and no `STAT_ERROR` | btime seconds observed; btime nanoseconds unavailable |
| `ino == 0` | file ID unavailable, because DDS1 cannot distinguish a real zero from missing identity |
| `ino != 0` and no `STAT_ERROR` | `posix_inode64`, low = inode, high = 0 |
| every DDS1 timestamp | one-second resolution; nanoseconds unavailable |
| valid `vol` index | volume observed through the migrated metadata-v3 descriptor |

Other DDS1 record flags retain their existing meanings. A zero size, allocation,
mtime or link count without `STAT_ERROR` remains an observed value; only the
documented sentinels above become unavailable.

#### Legacy metadata repair, and how reads see it before it is persisted

The first v4 migration gave legacy snapshots a one-slot volume table and, for
reports without an envelope, erased their counts. The repair
(`store/repair.rs`) rebuilds the tables from the stored records and recounts
erased counts; it is persisted under the writer lock (scan, remove, prune,
compact, disk edits). Reads must not write, so a read-only open applies the
same repair in memory to the metadata it lists, and caches it for the life of
the `Store`:

- volume tables, and DAMAGED for corrupt data, are exactly what the
  persisted repair writes, so every snapshot reads and compares as it will
  afterwards;
- erased counts are recomputed only for full snapshots, whose records the
  table pass reads anyway. Recounting a delta means reconstructing it: on
  the reporting user's store the full repair takes about 5 s, the view
  about 0.5 s, and a read-time view would pay that on every command. Until a writer persists the repair, those counts stay labelled
  unknown and are displayed as "not recorded", never as zero.

A store without the damage pays one metadata check. Counts labelled unknown
(also those of a cancelled scan) are never displayed as measured zeros.

The repair's rules (it rewrites metadata permanently, so it only writes what
the stored data proves):

- **Groups.** The legacy snapshots of one disk are repaired together, since
  each legacy scan numbered devices starting from the previous scan's. A
  snapshot without a disk ID is grouped only with the snapshots its delta
  chain links it to. A base outside the group (not usable, another disk,
  other data) is a fixed point: it is never changed, and a chain that
  reaches it is left as it is rather than failed against it.
- **Tables.** One length per group. A slot carries the root descriptor only
  in snapshots whose own root record uses it; everywhere else, including a
  slot that holds the root in another scan of the disk (a reboot changes
  device numbers, so that slot may have been another volume then), it is an
  `unrecorded-legacy-volume-*` placeholder. All snapshots whose root uses a
  slot name one volume there (the newest one's identity; a snapshot whose
  root is another volume is left as it is), so their tables agree index by
  index and their metadata-v3 delta chains stay valid. Each snapshot keeps
  its own descriptor (mount point, aliases) at that slot and as its root
  descriptor: only the identity has to agree. A delta
  whose root uses another slot than its base's cannot agree without naming
  the root on a slot that was another volume; it is left as it is (a v4
  remap would make older builds refuse the store, see above).
- **DAMAGED** is written only for proven corruption of the snapshot's own
  data file: a checksum, decode or header error while every block of it is
  read, or a full snapshot whose records do not start with a root. The
  status and error it had before stay in the error text. An I/O error, a
  missing file, a base that cannot be read or a table that cannot agree
  leaves the snapshot's metadata untouched.
- **Chains stay whole.** The repair rewrites every readable snapshot of a
  group, also those whose metadata looks healthy. A base is not rewritten
  while a delta stored on it keeps a table that the rewrite would make
  unreadable: it waits with the delta when its old form reads (so the delta
  does too), or while the delta is tried again (an I/O error). After the
  delta's last attempt the base is repaired without it, and the delta is
  reported as left behind.
- **Retries.** A snapshot left as it is is reported and tried again by later
  writer locks (a read error is also retried once at once), at most three
  times per repair revision, also when its metadata looks healthy (a delta
  that held its base back, or one left behind by its base's rewrite). The
  store-root file `legacy-repair.json` counts the attempts; it only limits
  retries, older builds ignore it, and deleting it makes the next writer lock
  try again. A snapshot whose metadata looks damaged but whose data is not
  legacy data is recorded there once, so it is not selected on every lock.
- **Interruptions.** Before its first metadata write a run lists in the
  ledger every snapshot it is about to rewrite; the next run selects them,
  and any metadata-v3 delta whose table no longer matches its base's, so a
  crash or a full disk partway through is finished by the next writer lock.
  If the list cannot be written, the run writes nothing. A migration runs
  the repair on its staged view only: one writer lock spends at most one
  attempt.
- **Failures.** A failure of one disk's group leaves that disk as it was and
  is reported; it never fails the writer lock. Only a crash, or metadata that
  cannot be listed at all, does.
- **Notices.** The repair reports when it starts, what it left or marked,
  and when it ends (nothing when it read and wrote nothing) (`diskdrift_storage::observe_repairs`;
  `diskdrift_app::maintenance` words it). The CLI prints the notices on
  stderr; the TUI shows them in its event line. On the reporting user's store
  the persisted repair takes about 5 s (release build).

#### Directory sizes from older bulk listings

A directory's own logical size is zero by definition: the walker counts
contents through the children and never reads a directory's logical length
from the OS. Its own allocated size is what the lister observes (`lstat`
blocks, `ATTR_DIR_ALLOCSIZE`, `AllocationSize`). It is unavailable only when
the filesystem does not report it.

Before this rule was enforced, the macOS `getattrlistbulk` lister wrote DDS2
directory records without either size bit. `top` and `diff` then treated
every directory as unmeasured. Such snapshots stay as stored. On read
(`Store::records`, `records_as`, `records_under`), a record gets the
following availability when it is a directory, has no `STAT_ERROR`, has
neither size bit, and belongs to a snapshot whose `options.lister` is
`getattrlistbulk`:

| Field | Read as |
|---|---|
| logical size | observed 0, by the definition above |
| allocated size, on the scan's root volume when it is APFS | observed 0: APFS reports no allocation blocks for directories |
| allocated size, on any other volume (for example a skipped mount point) | unavailable, because nothing measured it |

No other writer produces that pattern. DDS1 decoding, `StdLister`, the
Windows lister and the current bulk lister set at least the logical size. So
the rule cannot reinterpret a genuinely unmeasured value. The rule applies at
read time only. Deltas, rebases and compaction copy the stored records
unchanged, so no derived value is written back as if it had been observed.

#### Comparison rules

Path encoding, canonical component order, unknown record schema and
incompatible volume-identity namespace are hard fences that
`--allow-incompatible` cannot override and that cannot share a delta chain.
Different roots, exclusions and boundary options retain the existing override.

`posix_inode64` is compatible across DDS1 and DDS2 when volume scope matches.
Other file-ID scheme mismatches disable definite move and cross-snapshot
identity conclusions. Timestamps compare at the coarser common resolution: the
two instants are quantized with Euclidean division by the larger resolution
before equality is tested. Thus DDS1 seconds versus DDS2 nanoseconds does not
mark an unchanged file modified. Only fields available on both sides
participate in content equality; an availability change is reported as metadata
coverage, not silently as a content modification. The file ID is not part of
content equality. A file replaced in place (an atomic save) with the same
kind, sizes and timestamps is unchanged for a space diff, as it was for DDS1.
Storage equality (`exactly_equal`) still keeps the new ID.

A move is a deleted and an added file with the same scoped file ID, the same
observed allocated size and the same birth time at the common resolution.
The modification time is not compared: a file moved and then written in
place is the same file.

Different allocation semantics make allocated-byte deltas non-equivalent, but
do not prevent path/logical-size comparison. Diff, delta, rebase, remove and
compact enforce the same descriptor rules; rebase never creates a delta across
a hard fence.

#### Migration and commit point

The reader accepts DDS1 and DDS2. Store versions 1-4 open read-only without
writes. Migration is idempotent and does not rewrite DDS1 data in bulk.

To keep an interrupted migration readable by old builds, v4 is staged outside
the v1-v3 namespace:

1. Under the writer lock, create or resume `snapshots-v4/` metadata and
   `disks-v2.json`. Metadata v3 `dataFile` is store-relative, so it can point to
   an unchanged `snapshots/<legacy>.dds`; newly rewritten data lives under
   `snapshots-v4/`.
2. Build and verify the complete metadata-v3 and registry-v2 view. Files in
   `snapshots-v4/` and `disks-v2.json` are ignored by old readers while
   `store.json` still says version 1-3.
3. Flush staged files and directories to the degree supported by `fsops`.
4. Commit by one same-directory atomic replacement of `store.json` with a v4
   marker naming `snapshots-v4/` and `disks-v2.json`.

The committed marker is:

```json
{"format":"diskdrift-snapshots","version":4,"metadataDir":"snapshots-v4","registry":"disks-v2.json"}
```

Version 4 metadata paths are relative to the store root; they must remain below
it after lexical normalization. This permits legacy data in `snapshots/` and
new data in `snapshots-v4/` without duplicating either.

Before step 4, interruption leaves the old marker and complete old view; a new
build validates or rebuilds staging and resumes. After step 4, old builds reject
version 4 clearly and new builds see the complete v4 view. There is no metadata
generation mechanism. Normal snapshot publication remains unique temporary
data, flushed immutable data, then atomic metadata replacement. Recovery may
delete only unreferenced DiskDrift staging/data under the writer lock.

Legacy conversion rules are:

- store v1/meta v1 derives an exact Unix root from the DDS1 root record when
  data exists; otherwise the JSON root remains `legacy_string` exactness, and
  disk identity is weak and platform-qualified;
- store v2/meta v1 follows the same rule and retains timestamp stems;
- store v3/meta v2/registry v1 preserves lineage, marks established macOS
  identity or `legacy_unix`, and treats registry mount strings as display-only
  until the volume is seen again; and
- mixed v4 validates every stream descriptor and delta/base edge before use.

Golden migrations and injected interruption tests cover v1, v2, v3, registry
v1, both sides of the marker commit and every mixed DDS1/DDS2 operation.

### Platform storage operations

Add a private `storage::fsops::{unix,windows}` module for positional reads,
exclusive writer locks, file flushing and publication, parent durability where
available, private directory creation, same-file checks and allocated size.
The public store remains concrete.

Windows uses delete-sharing handles, `LockFileEx`, `FlushFileBuffers` and
same-volume publication with recovery. Because Windows does not offer the same
parent-directory durability primitive as POSIX, the guarantee is defined by
unique temporary names, flushed immutable data, atomic marker/metadata
replacement where the API succeeds, checksums, startup recovery and VM fault
evidence, not by claiming POSIX-equivalent `fsync` behavior.

## Alternatives considered

### Preserve DDS1 and add `cfg` blocks

Rejected as the architecture. It cannot losslessly preserve all Windows names,
does not represent 128-bit IDs or field availability, and would require a later
second format break. It remains acceptable only as a disposable compile spike.

### Runtime provider/plugin framework

Rejected. Trait objects and a broad provider API would enter hot paths, enlarge
the public contract and complicate the read-only audit before concrete platform
semantics are known. Static modules and the existing small stream/lister
contracts are sufficient.

### Rewrite every old snapshot during migration

Rejected. It creates unnecessary write amplification and temporary free-space
risk on machines where DiskDrift is used specifically because storage is low.
Mixed DDS1/DDS2 history is simpler and keeps read-only opening side-effect free.

## Consequences

- Phase 1 must change core, storage, app DTOs and TUI navigation before broad
  platform diagnostics begin.
- Snapshot format compatibility, footprint and peak RSS need benchmarks before
  DDS2 is frozen.
- A snapshot from another OS can be listed, verified, browsed, searched and
  analyzed offline; live operations are capability-gated by host/path encoding.
- Platform-specific measurements may expose different fields, but all use the
  same domain/scope/quality/provenance contract.
- Existing recorded macOS behavior and performance budgets remain regression
  gates.
- Linux and Windows establish native per-filesystem baselines before receiving
  fixed performance thresholds.
- The migration and every platform adapter remain subject to the repository's
  read-only and no-false-precision rules.
