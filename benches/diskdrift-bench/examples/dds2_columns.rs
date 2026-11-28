//! Where the bytes of a records snapshot go: encodes one scanned tree with the
//! shipped DDS1 and DDS2 record codecs and attributes the compressed size to
//! each column (each column compressed on its own per block with the shipped
//! zstd level, so the per-column numbers add up to slightly more than the
//! real block size, which compresses all columns together).
//!
//! Usage: `dds2_columns <root>`; scanning only reads the tree.
use diskdrift_core::native::PathEncoding;
use diskdrift_core::record::{Record, get_varint};
use diskdrift_core::walk::{self, WalkOptions};
use diskdrift_storage::codec::{self, Block, RecordEncoder, ZSTD_LEVEL};
use diskdrift_storage::{FileKind, StreamDescriptor};
use std::path::Path;
use std::sync::atomic::AtomicBool;

const DDS1_COLUMNS: &[&str] = &[
    "depth",
    "kind|flags",
    "name len",
    "name bytes",
    "size",
    "alloc",
    "mtime",
    "btime",
    "inode",
    "nlink|vol",
];
const DDS2_COLUMNS: &[&str] = &[
    "depth",
    "kind|flags",
    "availability",
    "name len",
    "name bytes",
    "size",
    "alloc",
    "mtime s",
    "mtime ns",
    "btime s",
    "btime ns",
    "file id low",
    "file id high",
    "nlink|vol",
];

fn encode(mut encoder: RecordEncoder, records: &[Record]) -> Vec<Block> {
    let mut blocks = Vec::new();
    for record in records {
        if let Some(block) = encoder.push(record).unwrap() {
            blocks.push(block);
        }
    }
    blocks.extend(encoder.finish().unwrap());
    blocks
}

fn attribute(label: &str, names: &[&str], blocks: &[Block], entries: usize) {
    let total: usize = blocks.iter().map(|b| b.data.len()).sum();
    let mut raw_by_col = vec![0usize; names.len()];
    let mut zstd_by_col = vec![0usize; names.len()];
    let mut context = 0usize;
    for block in blocks {
        let raw = codec::decompress(&block.data, block.raw_len, block.crc).unwrap();
        let mut s = raw.as_slice();
        let ctx_len = get_varint(&mut s).unwrap() as usize;
        context += ctx_len;
        s = &s[ctx_len..];
        let lens: Vec<usize> = (0..names.len())
            .map(|_| get_varint(&mut s).unwrap() as usize)
            .collect();
        for (i, len) in lens.into_iter().enumerate() {
            let (col, rest) = s.split_at(len);
            s = rest;
            raw_by_col[i] += len;
            zstd_by_col[i] += zstd::bulk::compress(col, ZSTD_LEVEL).unwrap().len();
        }
    }
    println!(
        "{label}: {total} bytes in {} blocks, {:.2} B/entry (block contexts {context} raw bytes)",
        blocks.len(),
        total as f64 / entries as f64
    );
    for (i, name) in names.iter().enumerate() {
        println!(
            "  {name:<14} raw {:>11}  zstd {:>10}  {:>6.3} B/entry",
            raw_by_col[i],
            zstd_by_col[i],
            zstd_by_col[i] as f64 / entries as f64
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let descriptor = StreamDescriptor::dds2(FileKind::Records, PathEncoding::UnixBytes).unwrap();
    if args.first().map(String::as_str) == Some("--file") {
        // Re-encode a stored records file (a copy, opened read-only) without
        // holding all records in memory.
        let path = Path::new(args.get(1).expect("usage: dds2_columns --file <data.dds>"));
        let stored = std::fs::metadata(path).unwrap().len();
        let file = diskdrift_storage::container::DataFile::open_lazy(path).unwrap();
        let mut dds1_encoder = RecordEncoder::new();
        let mut dds2_encoder = RecordEncoder::new_dds2(descriptor).unwrap();
        let (mut dds1, mut dds2) = (Vec::new(), Vec::new());
        let mut n = 0usize;
        for record in file.records_from(0).unwrap() {
            let record = record.unwrap();
            n += 1;
            dds1.extend(dds1_encoder.push(&record).unwrap());
            dds2.extend(dds2_encoder.push(&record).unwrap());
        }
        dds1.extend(dds1_encoder.finish().unwrap());
        dds2.extend(dds2_encoder.finish().unwrap());
        println!("{n} entries in {} ({stored} bytes on disk)", path.display());
        attribute("DDS1", DDS1_COLUMNS, &dds1, n);
        attribute("DDS2", DDS2_COLUMNS, &dds2, n);
        return;
    }
    let root = args
        .first()
        .expect("usage: dds2_columns <root> | --file <data.dds>");
    let lister = diskdrift_bench::jobs::lister_by_name("bulk");
    let cancel = AtomicBool::new(false);
    let mut records = Vec::new();
    let mut sink = |r: &Record, _: &Path| {
        records.push(r.clone());
        Ok(())
    };
    walk::walk(
        Path::new(root),
        lister.as_ref(),
        &WalkOptions {
            threads: 8,
            ..Default::default()
        },
        &mut sink,
        &cancel,
        None,
    )
    .unwrap();
    let n = records.len();
    println!("{n} entries under {root}");
    let dds1 = encode(RecordEncoder::new(), &records);
    attribute("DDS1", DDS1_COLUMNS, &dds1, n);
    let dds2 = encode(RecordEncoder::new_dds2(descriptor).unwrap(), &records);
    attribute("DDS2", DDS2_COLUMNS, &dds2, n);
    if std::env::var_os("DDS2_EXPERIMENTS").is_some() {
        experiments(&records);
        candidate(&dds2, n, &records);
        levels(&dds2, n);
        levels(&dds1, n);
    }
}

#[allow(dead_code)]
pub fn experiments(records: &[Record]) {
    use diskdrift_core::record::{EntryFields, put_varint, zigzag};
    let n = records.len() as f64;
    let mut stats = [0usize; 8];
    for r in records {
        if !r.available.contains(EntryFields::MTIME_NANOS) {
            stats[0] += 1;
            continue;
        }
        if r.mtime_nanos == 0 {
            stats[1] += 1
        } else if r.mtime_nanos % 1_000_000 == 0 {
            stats[2] += 1
        } else if r.mtime_nanos % 1000 == 0 {
            stats[3] += 1
        }
        if r.available.contains(EntryFields::BIRTH_TIME_NANOS) {
            if r.btime == r.mtime && r.btime_nanos == r.mtime_nanos {
                stats[4] += 1
            }
            if r.btime_nanos == 0 {
                stats[5] += 1
            } else if r.btime_nanos % 1000 == 0 {
                stats[6] += 1
            }
        } else {
            stats[7] += 1
        }
    }
    println!(
        "mtime ns unavailable {} | ns==0 {} | ms {} | us {} | btime==mtime {} | btime ns==0 {} | btime us {} | btime ns unavailable {}",
        stats[0], stats[1], stats[2], stats[3], stats[4], stats[5], stats[6], stats[7]
    );
    let chunk = 5700;
    type Enc = dyn Fn(&Record, &Record, &mut Vec<u8>);
    let variants: Vec<(&str, Box<Enc>)> = vec![
        (
            "A mtime ns d prev",
            Box::new(|r, p, o| put_varint(o, zigzag(r.mtime_nanos as i64 - p.mtime_nanos as i64))),
        ),
        (
            "A btime ns - mtime ns",
            Box::new(|r, _, o| put_varint(o, zigzag(r.btime_nanos as i64 - r.mtime_nanos as i64))),
        ),
        (
            "raw mtime ns",
            Box::new(|r, _, o| put_varint(o, r.mtime_nanos as u64)),
        ),
        (
            "raw btime ns",
            Box::new(|r, _, o| put_varint(o, r.btime_nanos as u64)),
        ),
        (
            "B mtime total d prev",
            Box::new(|r, p, o| {
                put_varint(
                    o,
                    zigzag(
                        (r.mtime as i128 * 1_000_000_000 + r.mtime_nanos as i128
                            - p.mtime as i128 * 1_000_000_000
                            - p.mtime_nanos as i128) as i64,
                    ),
                )
            }),
        ),
        (
            "B btime total - mtime total",
            Box::new(|r, _, o| {
                put_varint(
                    o,
                    zigzag(
                        (r.btime as i128 * 1_000_000_000 + r.btime_nanos as i128
                            - r.mtime as i128 * 1_000_000_000
                            - r.mtime_nanos as i128) as i64,
                    ),
                )
            }),
        ),
        (
            "B btime total d prev btime",
            Box::new(|r, p, o| {
                put_varint(
                    o,
                    zigzag(
                        (r.btime as i128 * 1_000_000_000 + r.btime_nanos as i128
                            - p.btime as i128 * 1_000_000_000
                            - p.btime_nanos as i128) as i64,
                    ),
                )
            }),
        ),
        (
            "btime s d prev btime",
            Box::new(|r, p, o| put_varint(o, zigzag(r.btime - p.btime))),
        ),
        (
            "btime ns d prev btime ns",
            Box::new(|r, p, o| put_varint(o, zigzag(r.btime_nanos as i64 - p.btime_nanos as i64))),
        ),
        (
            "mtime ns fixed4",
            Box::new(|r, _, o| o.extend_from_slice(&r.mtime_nanos.to_le_bytes())),
        ),
        (
            "mtime ns scaled",
            Box::new(|r, _, o| {
                let ns = r.mtime_nanos as u64;
                let v = if !ns.is_multiple_of(1000) {
                    ns << 2
                } else if !ns.is_multiple_of(1_000_000) {
                    (ns / 1000) << 2 | 1
                } else if ns != 0 {
                    (ns / 1_000_000) << 2 | 2
                } else {
                    3
                };
                put_varint(o, v)
            }),
        ),
        (
            "btime ns scaled",
            Box::new(|r, _, o| {
                let ns = r.btime_nanos as u64;
                let v = if !ns.is_multiple_of(1000) {
                    ns << 2
                } else if !ns.is_multiple_of(1_000_000) {
                    (ns / 1000) << 2 | 1
                } else if ns != 0 {
                    (ns / 1_000_000) << 2 | 2
                } else {
                    3
                };
                put_varint(o, v)
            }),
        ),
        (
            "alloc - expected",
            Box::new(|r, _, o| {
                put_varint(
                    o,
                    zigzag(r.alloc as i64 - (r.size.div_ceil(4096) * 4096) as i64),
                )
            }),
        ),
        (
            "alloc d prev",
            Box::new(|r, p, o| put_varint(o, zigzag(r.alloc.wrapping_sub(p.alloc) as i64))),
        ),
        (
            "nlink<<16|vol",
            Box::new(|r, _, o| put_varint(o, (r.nlink as u64) << 16 | r.vol as u64)),
        ),
    ];
    for (name, f) in &variants {
        let mut total = 0;
        for c in records.chunks(chunk) {
            let mut out = Vec::new();
            let mut prev = c[0].clone();
            for r in c {
                f(r, &prev, &mut out);
                prev = r.clone();
            }
            total += zstd::bulk::compress(&out, ZSTD_LEVEL).unwrap().len();
        }
        println!("  {name:<30} {:>6.3} B/entry", total as f64 / n);
    }
}

#[allow(dead_code)]
pub fn levels(blocks: &[Block], n: usize) {
    for level in [1, 3, 5, 6, 9, 12, 19] {
        let t = std::time::Instant::now();
        let mut total = 0;
        for b in blocks {
            let raw = codec::decompress(&b.data, b.raw_len, b.crc).unwrap();
            total += zstd::bulk::compress(&raw, level).unwrap().len();
        }
        println!(
            "  whole block zstd {level:>2}: {:>6.3} B/entry ({total} bytes, {:.2}s incl. decompress)",
            total as f64 / n as f64,
            t.elapsed().as_secs_f64()
        );
    }
}

/// Schema-2 candidate: DDS2 columns but alloc predicted from size, and every
/// column compressed as its own zstd frame.
#[allow(dead_code)]
pub fn candidate(blocks: &[Block], n: usize, records: &[Record]) {
    use diskdrift_core::record::{EntryFields, put_varint, zigzag};
    let mut frames = 0usize;
    let mut whole = 0usize;
    let mut i = 0usize;
    for b in blocks {
        let raw = codec::decompress(&b.data, b.raw_len, b.crc).unwrap();
        let mut s = raw.as_slice();
        let ctx_len = get_varint(&mut s).unwrap() as usize;
        let ctx = &s[..ctx_len];
        s = &s[ctx_len..];
        let lens: Vec<usize> = (0..14)
            .map(|_| get_varint(&mut s).unwrap() as usize)
            .collect();
        let mut cols: Vec<Vec<u8>> = Vec::new();
        for len in lens {
            let (c, rest) = s.split_at(len);
            s = rest;
            cols.push(c.to_vec());
        }
        // re-encode alloc and nlink|vol
        let recs = &records[i..i + b.count as usize];
        i += b.count as usize;
        cols[6].clear();
        cols[13].clear();
        let mut prev_nlink = 0u64;
        for r in recs {
            let size = if r.available.contains(EntryFields::LOGICAL_SIZE) {
                r.size
            } else {
                0
            };
            let alloc = if r.available.contains(EntryFields::ALLOCATED_SIZE) {
                r.alloc
            } else {
                size.div_ceil(4096) * 4096
            };
            put_varint(
                &mut cols[6],
                zigzag(alloc.wrapping_sub(size.div_ceil(4096) * 4096) as i64),
            );
            let nlink = if r.available.contains(EntryFields::LINK_COUNT) {
                r.nlink as u64
            } else {
                prev_nlink
            };
            prev_nlink = nlink;
            put_varint(&mut cols[13], nlink << 16 | r.vol as u64);
        }
        let mut raw2 = Vec::new();
        put_varint(&mut raw2, ctx.len() as u64);
        raw2.extend_from_slice(ctx);
        for c in &cols {
            put_varint(&mut raw2, c.len() as u64);
        }
        for c in &cols {
            raw2.extend_from_slice(c);
        }
        whole += zstd::bulk::compress(&raw2, ZSTD_LEVEL).unwrap().len();
        frames += zstd::bulk::compress(
            &raw2[..raw2.len() - cols.iter().map(Vec::len).sum::<usize>()],
            ZSTD_LEVEL,
        )
        .unwrap()
        .len();
        for c in &cols {
            frames += zstd::bulk::compress(c, ZSTD_LEVEL).unwrap().len() + 4;
        }
    }
    println!(
        "  candidate (alloc predicted, nlink carried), one frame: {:.3} B/entry ({whole} bytes)",
        whole as f64 / n as f64
    );
    println!(
        "  candidate, one frame per column:                   {:.3} B/entry ({frames} bytes)",
        frames as f64 / n as f64
    );
}
