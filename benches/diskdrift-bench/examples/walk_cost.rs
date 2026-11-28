//! Walker cost per entry with a production-like alias list: wall time, CPU
//! time (user + system, `getrusage`) and heap allocations (a counting global
//! allocator) for a walk that discards its records.
//!
//! Usage: `walk_cost <root> [trials] [threads]`. The alias list is what a scan
//! of `/` gets on this host (firmlinks) plus a store path, as the scan
//! service adds; scanning only reads the tree.
use diskdrift_core::record::Record;
use diskdrift_core::walk::{self, WalkOptions};
use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

struct Counting;

static ALLOCS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[cfg(unix)]
fn cpu_seconds() -> f64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

#[cfg(not(unix))]
fn cpu_seconds() -> f64 {
    0.0
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = PathBuf::from(
        args.first()
            .expect("usage: walk_cost <root> [trials] [threads]"),
    );
    let trials: usize = args.get(1).map_or(5, |t| t.parse().unwrap());
    let threads: usize = args.get(2).map_or(8, |t| t.parse().unwrap());
    let layout = diskdrift_platform::scan_layout(&root).unwrap();
    let mut alias_paths = diskdrift_platform::scan_layout(Path::new("/"))
        .unwrap()
        .alias_paths;
    alias_paths.extend(layout.alias_paths);
    alias_paths.insert(root.join(".diskdrift-store-alias"));
    let opts = WalkOptions {
        threads,
        same_filesystem_devs: layout.same_filesystem_devs,
        alias_paths,
        ..Default::default()
    };
    let lister = diskdrift_bench::jobs::lister_by_name("bulk");
    let (mut wall, mut cpu, mut allocs, mut bytes) = (vec![], vec![], vec![], vec![]);
    let mut entries = 0;
    for _ in 0..trials {
        let cancel = AtomicBool::new(false);
        let mut sink = |_: &Record, _: &Path| Ok(());
        let (a0, b0, c0, t0) = (
            ALLOCS.load(Ordering::Relaxed),
            BYTES.load(Ordering::Relaxed),
            cpu_seconds(),
            Instant::now(),
        );
        let report = walk::walk(&root, lister.as_ref(), &opts, &mut sink, &cancel, None).unwrap();
        wall.push(t0.elapsed().as_secs_f64());
        cpu.push(cpu_seconds() - c0);
        allocs.push((ALLOCS.load(Ordering::Relaxed) - a0) as f64);
        bytes.push((BYTES.load(Ordering::Relaxed) - b0) as f64);
        entries = report.entries;
    }
    let n = entries as f64;
    println!(
        "{} entries, {} aliases, {trials} trials, {threads} threads (medians): wall {:.2} s | cpu {:.2} s ({:.2} us/entry) | allocations {:.0} ({:.2}/entry), {:.1} MB ({:.0} B/entry)",
        entries,
        opts.alias_paths.len(),
        median(wall),
        median(cpu.clone()),
        median(cpu) / n * 1e6,
        median(allocs.clone()),
        median(allocs) / n,
        median(bytes.clone()) / 1e6,
        median(bytes) / n,
    );
}
