//! Text output for scans, snapshot lists, top and diff.

use super::table::{Align, Table, ellipsize_start};
use crate::core::diff::{Change, DiffItem, NetChange, Tally};
use crate::core::top::TopItem;
use crate::core::units::{SizeUnits, format_count, format_delta, format_size};
use crate::diagnostics::measurement::Quality;
use crate::snapshots::{DiffResult, ScanOutcome, SnapshotList, TopResult};
use crate::storage::{SnapshotMeta, Status};
use diskdrift_core::native::NativePath;
use std::fmt::Write;

fn display_path(p: &NativePath) -> String {
    p.display()
}

/// Under a snapshot list in which a snapshot with data shows no counts.
pub const UNRECORDED_COUNTS_NOTE: &str = "\"-\" for a snapshot with data: its counts are not recorded (an earlier DiskDrift version lost them). The next command that changes the store, such as a scan, recomputes them from the stored records.";

fn short_time(rfc: &str) -> String {
    // 2026-10-21T14:03:12+02:00 -> 2026-10-21 14:03
    rfc.get(..16)
        .map(|s| s.replace('T', " "))
        .unwrap_or_else(|| rfc.to_string())
}

fn coverage(m: &SnapshotMeta) -> String {
    let c = coverage_only(m);
    if m.options.careful && m.status.is_usable() {
        format!("{c}, careful")
    } else {
        c
    }
}

fn coverage_only(m: &SnapshotMeta) -> String {
    match (m.status, m.recorded_counts()) {
        (Status::Completed, _) => "complete".into(),
        (Status::Partial, Some(c)) => format!("partial ({} unreadable dirs)", c.inaccessible_dirs),
        (Status::Partial, None) => "partial".into(),
        (Status::Damaged, _) => "damaged".into(),
        (Status::InProgress, _) => "scanning…".into(),
        (_, _) => "-".into(),
    }
}

/// What one snapshot is, for a detail line under a list of snapshots: whether
/// it holds data, why not, what it left out, and how long it took.
pub fn snapshot_detail(m: &SnapshotMeta) -> Vec<String> {
    let mut out = Vec::new();
    let c = m.recorded_counts();
    let took = c
        .filter(|c| c.elapsed_ms > 0)
        .map(|c| format!(" in {:.0} s", c.elapsed_ms as f64 / 1000.0))
        .unwrap_or_default();
    out.push(match m.status {
        Status::Completed => format!("Complete{took}: every folder could be read."),
        Status::Partial => format!(
            "Partial{took}: {} folder(s) could not be read (often missing {}); their contents are not in it.",
            c.map(|c| c.inaccessible_dirs.to_string())
                .unwrap_or_else(|| "some (count not recorded)".into()),
            if m.volume.fs_type.eq_ignore_ascii_case("apfs") {
                "Full Disk Access"
            } else {
                "filesystem access"
            }
        ),
        Status::Cancelled => "Cancelled before it finished: it holds no data, so it cannot be browsed or compared.".into(),
        Status::Failed => format!("Failed: {}. It holds no data.", m.error.as_deref().unwrap_or("no reason recorded")),
        Status::InProgress => "Not finished: still running, or interrupted (then it holds no data).".into(),
        Status::Damaged => "Damaged: its data could not be validated, so it cannot be browsed, compared, or used as a base.".into(),
    });
    let mut scope = Vec::new();
    if m.options.careful {
        scope.push("careful scan (mounted read-only, one thread)".into());
    }
    if !m.options.exclude.is_empty() {
        scope.push(format!("excluded: {}", m.options.exclude.join(", ")));
    }
    if m.options.stay_on_filesystem {
        scope.push("stayed on one filesystem".into());
    }
    if let Some(c) = c.filter(|c| c.skipped_mounts > 0) {
        scope.push(format!("{} other volume(s) skipped", c.skipped_mounts));
    }
    if !scope.is_empty() {
        out.push(format!("Scope: {}.", scope.join(" · ")));
    }
    out
}

/// "#15 2026-11-04 11:06", with "(background scan)" or the name the user gave.
pub fn scan_title(m: &SnapshotMeta) -> String {
    if m.name.starts_with("auto-") {
        format!("#{} {} (background scan)", m.id, short_time(&m.started_at))
    } else if crate::snapshots::is_default_name(&m.name) {
        format!("#{} {}", m.id, short_time(&m.started_at))
    } else {
        format!("#{} {} “{}”", m.id, short_time(&m.started_at), m.name)
    }
}

/// What became of a scan that left no usable data, for one line under the
/// last usable scan: "#15 2026-11-04 11:06 — cancelled after 1,908,474
/// entries; only its record is kept, no data". A cancelled or failed scan
/// keeps its metadata (with the counts it reached) and no data file.
pub fn last_attempt(m: &SnapshotMeta) -> String {
    let entries = m
        .recorded_counts()
        .filter(|c| c.entries > 0)
        .map(|c| format!(" after {}", super::entries(c.entries)))
        .unwrap_or_default();
    let reason = |fallback: &str| {
        m.error
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .unwrap_or(fallback)
            .to_string()
    };
    let what = match m.status {
        Status::Cancelled => {
            format!("cancelled{entries}; only its record is kept, no data")
        }
        Status::Failed => format!("failed: {}; it holds no data", reason("no reason recorded")),
        Status::Damaged => format!(
            "damaged: {}; its data cannot be used",
            reason("its data could not be validated")
        ),
        Status::InProgress => {
            "not finished (still running, or interrupted); it holds no data".into()
        }
        Status::Completed | Status::Partial => coverage_only(m),
    };
    format!("{} — {what}", scan_title(m))
}

fn headline_status(m: &SnapshotMeta) -> String {
    match (m.status, m.recorded_counts()) {
        (Status::Partial, Some(c)) => format!("PARTIAL: {} unreadable dirs", c.inaccessible_dirs),
        (s, _) => s.to_string(),
    }
}

pub fn scan_size(c: &diskdrift_core::walk::WalkReport, bytes: u64, u: SizeUnits) -> String {
    match c.measurement.as_ref().and_then(|m| m.quality) {
        Some(Quality::Observed) => format_size(bytes, u),
        Some(Quality::Estimated) => format!("~{}", format_size(bytes, u)),
        Some(Quality::LowerBound) => format!("≥ {}", format_size(bytes, u)),
        _ => "unknown".into(),
    }
}

/// The answer first, for the TUI after a scan: what was saved, what it left
/// out, and what changed since the previous scan of the same folder.
pub fn scan_summary(
    o: &ScanOutcome,
    prev: Option<&SnapshotMeta>,
    now: i64,
    u: SizeUnits,
) -> Vec<String> {
    let m = &o.snapshot;
    if o.cancelled {
        let reached = m
            .counts
            .as_ref()
            .filter(|c| c.entries > 0)
            .map(|c| format!(" after {}", super::entries(c.entries)))
            .unwrap_or_default();
        return vec![
            format!("Scan of {} cancelled{reached}: none of its data was kept.", m.root),
            format!(
                "The history lists it as #{} CANCELLED: a record only, it cannot be browsed or compared. Earlier scans are unchanged.",
                m.id
            ),
            o.migration
                .notice()
                .map(|notice| format!("Note: {notice}"))
                .unwrap_or_default(),
        ]
        .into_iter()
        .filter(|line| !line.is_empty())
        .collect();
    }
    let mut out = Vec::new();
    let Some(c) = m.counts.as_ref() else {
        return vec![format!("Saved as scan #{} of {}.", m.id, m.root)];
    };
    let partial = m.status == Status::Partial;
    out.push(format!(
        "Saved as scan #{}: {} holds {} in {} entries (scanned in {:.0} s).",
        m.id,
        m.root,
        scan_size(c, c.allocated_bytes, u),
        format_count(c.entries),
        c.elapsed_ms as f64 / 1000.0
    ));
    if partial {
        out.push(format!(
            "{} folders could not be read, so sizes are lower bounds. Grant the required filesystem access to your terminal to let DiskDrift read them.",
            format_count(c.inaccessible_dirs)
        ));
    }
    match prev.and_then(|p| p.recorded_counts().map(|pc| (p, pc))) {
        Some((p, pc)) => {
            let delta = c.allocated_bytes as i128 - pc.allocated_bytes as i128;
            let (from, to) = (
                format_size(pc.allocated_bytes, u),
                format_size(c.allocated_bytes, u),
            );
            let range = if from == to {
                String::new()
            } else {
                format!(" ({from} → {to})")
            };
            out.push(format!(
                "Since {}: {} tracked{range}.",
                crate::snapshots::scan_label(p, now),
                format_delta(delta, u)
            ));
        }
        None => out.push(format!(
            "First scan of {} with these settings: scan it again later to see what grew.",
            m.root
        )),
    }
    if let Some(s) = &m.space_after {
        out.push(format!(
            "Free space now: {} available.",
            s.available_important_bytes
                .or(s.available_bytes)
                .map(|b| format_size(b, u))
                .unwrap_or_else(|| "unknown".into())
        ));
    }
    out
}

/// The answer first, for the TUI after a scan that failed: what happened and
/// what is left. A failure never leaves data behind (its record, when one was
/// written, is listed as FAILED).
pub fn scan_failed_summary(error: &str) -> Vec<String> {
    vec![
        format!("Scan failed: {error}"),
        "No data of it was kept; earlier scans are unchanged. If it got as far as being recorded, the history lists it as FAILED.".into(),
    ]
}

/// The change in tracked size of `m` since `prev`, for a one-line message:
/// "+1.2 GB tracked since scan #4", "no change since scan #4", "first scan of it".
pub fn tracked_change(m: &SnapshotMeta, prev: Option<&SnapshotMeta>, u: SizeUnits) -> String {
    let lower = if m.status == Status::Partial {
        " (some folders unreadable: a lower bound)"
    } else {
        ""
    };
    match (
        m.counts.as_ref(),
        prev.and_then(|p| p.recorded_counts().map(|pc| (p, pc))),
    ) {
        (Some(c), Some((p, pc))) => {
            let delta = c.allocated_bytes as i128 - pc.allocated_bytes as i128;
            if delta == 0 {
                format!("no change in tracked size since scan #{}{lower}", p.id)
            } else {
                format!(
                    "{} tracked since scan #{}{lower}",
                    format_delta(delta, u),
                    p.id
                )
            }
        }
        (Some(c), None) => format!(
            "first scan of {}: {} tracked{lower}",
            m.root,
            format_size(c.allocated_bytes, u)
        ),
        (None, _) => format!("scan #{} saved", m.id),
    }
}

/// Unresolved roots an elevated scan lists in text; `--json` has them all.
const MAX_UNRESOLVED_LISTED: usize = 20;

pub fn scan_outcome(o: &ScanOutcome, u: SizeUnits) -> String {
    let m = &o.snapshot;
    let mut out = String::new();
    let c = m.counts.as_ref();
    if o.cancelled {
        let _ = writeln!(
            out,
            "Scan cancelled after {} entries; snapshot {} recorded as CANCELLED (no data kept).",
            format_count(c.map(|c| c.entries).unwrap_or(0)),
            m.id
        );
        if let Some(notice) = o.migration.notice() {
            let _ = writeln!(out, "Note: {notice}");
        }
        return out;
    }
    let careful = if m.options.careful {
        ", careful scan (one thread)"
    } else {
        ""
    };
    let _ = writeln!(
        out,
        "Snapshot {} '{}' — {}{careful}",
        m.id,
        m.name,
        headline_status(m)
    );
    let _ = writeln!(
        out,
        "  Root:        {} on {} ({})",
        m.root,
        m.volume.name.as_deref().unwrap_or("?"),
        m.volume.fs_type
    );
    if let Some(d) = &o.disk {
        let first = if d.new {
            ", seen for the first time"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "  Disk:        {} ({}){first}",
            d.disk.display_name(),
            d.disk.id
        );
    }
    if let Some(c) = c {
        let _ = writeln!(
            out,
            "  Entries:     {} ({} files, {} directories, {} symlinks, {} other) in {:.1}s",
            format_count(c.entries),
            format_count(c.files),
            format_count(c.dirs),
            format_count(c.symlinks),
            format_count(c.others),
            c.elapsed_ms as f64 / 1000.0
        );
        let _ = writeln!(
            out,
            "  Tracked:     {} allocated, {} logical",
            scan_size(c, c.allocated_bytes, u),
            scan_size(c, c.logical_bytes, u)
        );
        if c.hardlink_duplicates > 0 {
            let _ = writeln!(
                out,
                "  Hardlinks:   {} extra paths counted once",
                format_count(c.hardlink_duplicates)
            );
        }
        if c.skipped_mounts > 0 || c.excluded > 0 {
            let _ = writeln!(
                out,
                "  Skipped:     {} other filesystems, {} excluded directories",
                c.skipped_mounts, c.excluded
            );
        }
        if c.issue_count > 0 {
            let _ = writeln!(
                out,
                "  Unreadable:  {} directories, {} entries ({} issues; first ones below)",
                c.inaccessible_dirs, c.stat_errors, c.issue_count
            );
            for i in c.issues.iter().take(5) {
                let _ = writeln!(out, "               {} — {}", i.path, i.message);
            }
        }
    }
    if let Some(e) = &o.elevation {
        use crate::privilege_flow::ElevationPath;
        match e.path {
            ElevationPath::Elevated => {
                let _ = writeln!(out, "  Elevation:   read-only scan of {}", m.root);
                let unresolved = &e.unresolved_roots;
                if !unresolved.is_empty() {
                    let _ = writeln!(out, "  Inaccessible: {}", unresolved.len());
                    for i in unresolved.iter().take(MAX_UNRESOLVED_LISTED) {
                        let _ = writeln!(out, "               {}", i.path);
                    }
                    if unresolved.len() > MAX_UNRESOLVED_LISTED {
                        let _ = writeln!(
                            out,
                            "               and {} more (see --json)",
                            unresolved.len() - MAX_UNRESOLVED_LISTED
                        );
                    }
                }
            }
            ElevationPath::ContinuedWithoutElevation => {
                let _ = writeln!(
                    out,
                    "  Elevation:   continued without elevated access: sizes are a lower bound"
                );
            }
            ElevationPath::Normal => {}
        }
    }
    if let Some(s) = &m.space_after {
        let _ = writeln!(
            out,
            "  OS free now: {} (available {})",
            s.free_bytes
                .map(|b| format_size(b, u))
                .unwrap_or_else(|| "unknown".into()),
            s.available_important_bytes
                .map(|b| format_size(b, u))
                .unwrap_or_else(|| "-".into())
        );
    }
    let _ = writeln!(
        out,
        "  Stored:      {} on disk; store total {} at {}",
        format_size(m.storage.bytes_on_disk, u),
        format_size(o.store_bytes, u),
        o.store_path.display()
    );
    match &o.rebase {
        crate::storage::Rebase::Converted { id, freed_bytes } => {
            let _ = writeln!(
                out,
                "  History:     snapshot {id} compacted to a delta against this one ({} freed)",
                format_size(*freed_bytes, u)
            );
        }
        crate::storage::Rebase::KeptFull { id, reason } => {
            let _ = writeln!(
                out,
                "  History:     snapshot {id} kept as a full snapshot: {reason}"
            );
        }
        crate::storage::Rebase::Nothing => {}
    }
    if let Some(e) = &o.rebase_error {
        let _ = writeln!(
            out,
            "  Note:        previous snapshot left uncompacted ({e})"
        );
    }
    if let Some(notice) = o.migration.notice() {
        let _ = writeln!(out, "  Note:        {notice}");
    }
    out
}

pub fn snapshot_list(l: &SnapshotList, u: SizeUnits) -> String {
    if let Some(d) = &l.disk
        && l.snapshots.is_empty()
    {
        return format!("No snapshots of disk {} ({}).\n", d.display_name(), d.id);
    }
    if !l.store_exists || l.snapshots.is_empty() {
        return format!(
            "No snapshots in {}. Run `diskdrift scan` to create a baseline.\n",
            l.store_path.display()
        );
    }
    // The disk column only when it tells snapshots apart.
    let with_disk = l.disk_count > 1 && l.disk.is_none();
    let mut cols = vec![
        ("ID", Align::Right),
        ("Name", Align::Left),
        ("Started", Align::Left),
    ];
    if with_disk {
        cols.push(("Disk", Align::Left));
    }
    cols.extend([
        ("Root", Align::Left),
        ("Status", Align::Left),
        ("Coverage", Align::Left),
        ("Entries", Align::Right),
        ("Allocated", Align::Right),
        ("Stored", Align::Right),
        ("Kind", Align::Left),
    ]);
    let mut t = Table::new(&cols);
    for r in &l.snapshots {
        let m = &r.meta;
        let mut row = vec![m.id.to_string(), m.name.clone(), short_time(&m.started_at)];
        if with_disk {
            row.push(r.disk_name.clone().unwrap_or_else(|| "-".into()));
        }
        row.extend([
            m.root.clone(),
            m.status.to_string(),
            coverage(m),
            m.recorded_counts()
                .map(|c| c.entries.to_string())
                .unwrap_or_else(|| "-".into()),
            m.recorded_counts()
                .map(|c| format_size(c.allocated_bytes, u))
                .unwrap_or_else(|| "-".into()),
            format_size(r.size_on_disk, u),
            match (m.status.is_usable(), m.storage.base) {
                (false, _) => "-".into(),
                (true, None) => "full".into(),
                (true, Some(b)) => format!("delta→{b}"),
            },
        ]);
        t.row(row);
    }
    let mut out = String::new();
    if let Some(d) = &l.disk {
        let _ = writeln!(out, "Disk {} ({}):", d.display_name(), d.id);
    }
    out.push_str(&t.render());
    if l.snapshots
        .iter()
        .any(|r| r.meta.status.is_usable() && r.meta.recorded_counts().is_none())
    {
        out.push_str(UNRECORDED_COUNTS_NOTE);
        out.push('\n');
    }
    let _ = writeln!(
        out,
        "Store: {} — {} on disk",
        l.store_path.display(),
        format_size(l.store_bytes, u)
    );
    let _ = writeln!(
        out,
        "Hash evidence: {} on disk (separate from snapshots)",
        format_size(l.evidence_bytes, u)
    );
    out
}

pub fn top_size(i: &TopItem, bytes: u64, u: SizeUnits) -> String {
    if i.incomplete && i.entries == 0 {
        "unknown".into()
    } else if i.incomplete {
        format!("≥ {}", format_size(bytes, u))
    } else {
        format_size(bytes, u)
    }
}

pub fn top_total_size(r: &diskdrift_core::top::TopReport, u: SizeUnits) -> String {
    match r.allocated_quality() {
        Quality::Observed => format_size(r.total_allocated, u),
        Quality::LowerBound => format!("≥ {}", format_size(r.total_allocated, u)),
        _ => "unknown".into(),
    }
}

/// "Before" of a diff row. An added entry did not exist before: 0 B, a known
/// zero, whatever is known of it now.
pub fn diff_old_size(i: &DiffItem, u: SizeUnits) -> String {
    if i.change == Change::Added {
        format_size(0, u)
    } else if i.delta_allocated == i64::MIN
        || matches!(i.change, Change::NewlyVisible | Change::NoLongerVisible)
    {
        "unknown".into()
    } else {
        format_size(i.old_allocated, u)
    }
}

/// "After" of a diff row; a deleted entry no longer exists: 0 B.
pub fn diff_new_size(i: &DiffItem, u: SizeUnits) -> String {
    if i.change == Change::Deleted {
        format_size(0, u)
    } else if i.delta_allocated == i64::MIN
        || matches!(i.change, Change::NewlyVisible | Change::NoLongerVisible)
    {
        "unknown".into()
    } else {
        format_size(i.new_allocated, u)
    }
}

pub fn diff_delta(i: &DiffItem, u: SizeUnits) -> String {
    if i.delta_allocated == i64::MIN
        || matches!(i.change, Change::NewlyVisible | Change::NoLongerVisible)
    {
        "unknown".into()
    } else {
        format_delta(i.delta_allocated as i128, u)
    }
}

/// The allocated bytes of a tally; an empty one is a known 0 B.
fn tally_size(t: &Tally, u: SizeUnits) -> String {
    match t.allocated_quality() {
        Quality::Observed => format_size(t.allocated_bytes, u),
        Quality::LowerBound => format!("≥{}", format_size(t.allocated_bytes, u)),
        _ => "unknown".into(),
    }
}

/// Value and detail of a tracked-change row. When some entries' size is
/// unknown on a side, the change of all the others is observed: it is shown,
/// marked "(partial)", with what it leaves out, rather than making the whole
/// row unknown. It is not a bound: what is left out can move it either way.
fn tracked_change_cells(
    change: NetChange,
    (old, new): (u64, u64),
    what: &str,
    u: SizeUnits,
) -> (String, String) {
    let totals = format!("{} → {}", format_size(old, u), format_size(new, u));
    match change {
        NetChange::Observed(net) => (format_delta(net, u), totals),
        NetChange::Partial {
            known,
            excluded,
            mounts,
        } => {
            let left_out = if excluded == mounts {
                format!(
                    "{excluded} mount point(s) of other volumes, not scanned, whose {what} is unknown"
                )
            } else if mounts > 0 {
                format!(
                    "{excluded} entries whose {what} is unknown ({mounts} of them mount points of other volumes)"
                )
            } else {
                format!("{excluded} entries whose {what} is unknown")
            };
            (
                format!("{} (partial)", format_delta(known, u)),
                format!("{totals}, without {left_out}"),
            )
        }
        NetChange::Unknown => ("unknown".into(), "unknown".into()),
    }
}

fn top_rows(t: &mut Table, items: &[TopItem], u: SizeUnits) {
    for i in items {
        t.row([
            top_size(i, i.allocated_bytes, u),
            top_size(i, i.logical_bytes, u),
            if i.kind == crate::core::record::Kind::Dir {
                i.entries.to_string()
            } else {
                String::new()
            },
            format!(
                "{}{}",
                display_path(&i.path),
                if i.incomplete { "  (incomplete)" } else { "" }
            ),
        ]);
    }
}

pub fn top(r: &TopResult, u: SizeUnits, files: bool, dirs: bool) -> String {
    let m = &r.snapshot;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Snapshot {} '{}' ({}, {}) — {} entries, {} allocated",
        m.id,
        m.name,
        short_time(&m.started_at),
        m.status,
        if r.report.entries == 0 {
            "unknown".into()
        } else {
            format_count(r.report.entries)
        },
        top_total_size(&r.report, u)
    );
    if dirs && !r.report.dirs.is_empty() {
        out.push_str(if r.deepest {
            "\nDeepest large directories (inclusive; parents that mostly repeat a listed child left out):\n"
        } else {
            "\nLargest directories (inclusive):\n"
        });
        let mut t = Table::new(&[
            ("Allocated", Align::Right),
            ("Logical", Align::Right),
            ("Entries", Align::Right),
            ("Path", Align::Left),
        ]);
        top_rows(&mut t, &r.report.dirs, u);
        out.push_str(&t.render());
    }
    if files && !r.report.files.is_empty() {
        out.push_str("\nLargest files:\n");
        let mut t = Table::new(&[
            ("Allocated", Align::Right),
            ("Logical", Align::Right),
            ("", Align::Right),
            ("Path", Align::Left),
        ]);
        top_rows(&mut t, &r.report.files, u);
        out.push_str(&t.render());
    }
    out
}

fn change_label(c: Change) -> &'static str {
    match c {
        Change::Unchanged => "same",
        Change::Added => "new",
        Change::Deleted => "deleted",
        Change::Modified => "changed",
        Change::NewlyVisible => "now visible",
        Change::NoLongerVisible => "not visible",
        Change::CoverageChanged => "coverage changed",
    }
}

fn item_rows(t: &mut Table, items: &[DiffItem], u: SizeUnits) {
    for i in items {
        t.row([
            diff_delta(i, u),
            diff_old_size(i, u),
            diff_new_size(i, u),
            if i.is_dir {
                String::new()
            } else {
                change_label(i.change).into()
            },
            ellipsize_start(&display_path(&i.path), 110),
        ]);
    }
}

fn item_table() -> Table {
    Table::new(&[
        ("Change", Align::Right),
        ("Before", Align::Right),
        ("After", Align::Right),
        ("", Align::Left),
        ("Path", Align::Left),
    ])
}

pub fn diff(r: &DiffResult, u: SizeUnits, files: bool, dirs: bool) -> String {
    let mut out = String::new();
    let (a, b) = (&r.old, &r.new);
    let _ = writeln!(
        out,
        "Comparing snapshot {} '{}' ({}) → {} '{}' ({})",
        a.id,
        a.name,
        short_time(&a.started_at),
        b.id,
        b.name,
        short_time(&b.started_at)
    );
    if let Some(p) = &r.path {
        let _ = writeln!(out, "Restricted to {}", p.display());
    }
    if let Some(why) = &r.non_equivalent {
        let _ = writeln!(out, "WARNING: non-equivalent snapshots ({why})");
    }
    let s = &r.report.summary;
    let known = s.has_measurements();
    let macos_terms = a.volume.fs_type.eq_ignore_ascii_case("apfs")
        || b.volume.fs_type.eq_ignore_ascii_case("apfs");
    out.push('\n');
    let mut t = Table::new(&[
        ("", Align::Left),
        ("Value", Align::Right),
        ("Detail", Align::Left),
    ]);
    if let Some(sp) = &r.space {
        t.row([
            "1. OS free space change".into(),
            sp.free_consumed_bytes
                .map(|bytes| format_delta(-bytes, u))
                .unwrap_or_else(|| "unknown".into()),
            "statfs, end of each scan".into(),
        ]);
        if let Some(av) = sp.available_consumed_bytes {
            t.row([
                "   OS available change".into(),
                format_delta(-av, u),
                if macos_terms {
                    "incl. purgeable (as Finder)".into()
                } else {
                    "includes OS-reported available space".into()
                },
            ]);
        }
    } else {
        t.row([
            "1. OS free space change".into(),
            "unknown".into(),
            "not recorded".into(),
        ]);
    }
    let (value, detail) = tracked_change_cells(
        s.net_logical_change(),
        (s.old_total_logical, s.new_total_logical),
        "logical size",
        u,
    );
    t.row(["2. Tracked logical change".into(), value, detail]);
    let (value, detail) = tracked_change_cells(
        s.net_allocated_change(),
        (s.old_total_allocated, s.new_total_allocated),
        "allocated size",
        u,
    );
    t.row(["3. Tracked allocated change".into(), value, detail]);
    t.row([
        "4. Coverage changes".into(),
        if known {
            format!(
                "{} / {}",
                tally_size(&s.newly_visible, u),
                tally_size(&s.no_longer_visible, u)
            )
        } else {
            "unknown".into()
        },
        if known {
            format!(
                "now visible: {} entries / no longer visible: {} entries",
                s.newly_visible.count, s.no_longer_visible.count
            )
        } else {
            "unknown".into()
        },
    ]);
    match (r.unreconciled_bytes, s.net_allocated_quality()) {
        _ if r.path.is_some() => t.row([
            "5. Unreconciled difference".into(),
            "n/a".into(),
            "not attributable to a path (see notes)".into(),
        ]),
        (Some(x), Quality::Observed) => t.row([
            "5. Unreconciled difference".into(),
            format_delta(x, u),
            "OS-consumed minus tracked growth (diagnostic, not proof)".into(),
        ]),
        _ => t.row([
            "5. Unreconciled difference".into(),
            "unknown".into(),
            "tracked allocation is incomplete or unavailable".into(),
        ]),
    }
    out.push_str(&t.render());
    if known {
        let modified = if s.size_changes_classified {
            format!(
                "{} grew (+{}), {} shrank (-{}), {} changed same size",
                s.grown.count,
                tally_size(&s.grown, u),
                s.shrunk.count,
                tally_size(&s.shrunk, u),
                s.modified_same_size,
            )
        } else {
            "grew / shrank / changed same size: unknown (allocated sizes not comparable)".into()
        };
        let coverage = if s.size_coverage_changed > 0 {
            format!(
                ", {} with a size recorded in one snapshot only",
                s.size_coverage_changed
            )
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "\n  {} new ({}), {} deleted ({}), {modified}, {} unchanged{coverage}",
            s.added.count,
            tally_size(&s.added, u),
            s.deleted.count,
            tally_size(&s.deleted, u),
            s.unchanged
        );
    } else {
        out.push_str("\n  Comparison summary: unknown\n");
    }
    if known && s.moved > 0 {
        let _ = writeln!(
            out,
            "  {} files moved or renamed ({}), matched by inode",
            s.moved,
            format_size(s.moved_bytes, u)
        );
    }
    if dirs && !r.report.growing_dirs.is_empty() {
        out.push_str("\nDirectories that grew most (inclusive):\n");
        let mut t = item_table();
        item_rows(&mut t, &r.report.growing_dirs, u);
        out.push_str(&t.render());
    }
    if files && !r.report.files.is_empty() {
        out.push_str("\nChanged files:\n");
        let mut t = item_table();
        item_rows(&mut t, &r.report.files, u);
        out.push_str(&t.render());
    }
    if dirs && !r.report.shrinking_dirs.is_empty() {
        out.push_str("\nDirectories that shrank most:\n");
        let mut t = item_table();
        item_rows(&mut t, &r.report.shrinking_dirs, u);
        out.push_str(&t.render());
    }
    if !r.report.moves.is_empty() {
        out.push_str("\nLargest moves:\n");
        for m in r.report.moves.iter().take(10) {
            let _ = writeln!(
                out,
                "  {:>10}  {} → {}",
                format_size(m.allocated, u),
                display_path(&m.from),
                display_path(&m.to)
            );
        }
    }
    out.push_str("\nNotes:\n");
    for n in &r.notes {
        let _ = writeln!(out, "  - {n}");
    }
    out
}

#[cfg(test)]
mod wording_tests {
    use super::*;
    use crate::diagnostics::measurement::Envelope;
    use crate::snapshots::SpaceChange;
    use diskdrift_core::diff::DiffReport;
    use diskdrift_storage::VolumeIdentity;

    fn meta(fs_type: &str) -> SnapshotMeta {
        SnapshotMeta {
            format_version: 1,
            id: 1,
            name: "test".into(),
            root: "/".into(),
            root_native: None,
            disk: None,
            root_in_volume: None,
            root_in_volume_native: None,
            status: Status::Partial,
            started_at: "2026-01-01T00:00:00Z".into(),
            finished_at: None,
            volume: VolumeIdentity {
                fs_type: fs_type.into(),
                mount_point: "/".into(),
                ..Default::default()
            },
            volumes: Vec::new(),
            options: Default::default(),
            space_before: None,
            space_after: None,
            storage: Default::default(),
            counts: Some(diskdrift_core::walk::WalkReport {
                inaccessible_dirs: 1,
                ..Default::default()
            }),
            error: None,
            diskdrift_version: "test".into(),
        }
    }

    fn full_outcome(elevation: Option<crate::privilege_flow::ElevationSummary>) -> ScanOutcome {
        ScanOutcome {
            snapshot: meta("apfs"),
            cancelled: false,
            store_path: std::path::PathBuf::from("target/store"),
            store_bytes: 1,
            rebase: diskdrift_storage::Rebase::Nothing,
            rebase_error: None,
            disk: None,
            migration: diskdrift_storage::MigrationOutcome::V4Active,
            elevation,
        }
    }

    fn summary(
        path: crate::privilege_flow::ElevationPath,
        unresolved: &[&str],
    ) -> crate::privilege_flow::ElevationSummary {
        crate::privilege_flow::ElevationSummary {
            path,
            operation: Some(crate::elevated::HelperOperation::FullScan),
            session_id: Some("abc".into()),
            requested_roots: vec!["/".into()],
            successful_roots: vec!["/".into()],
            unresolved_roots: unresolved
                .iter()
                .map(|p| diskdrift_core::walk::WalkIssue {
                    kind: diskdrift_core::walk::IssueKind::PermissionDenied,
                    path: (*p).into(),
                    message: "denied".into(),
                    native_path: NativePath::unix(p.as_bytes().to_vec()),
                    os_error_kind: None,
                    os_error_code: None,
                    volume_key: None,
                })
                .collect(),
        }
    }

    #[test]
    fn unrecorded_counts_are_listed_as_not_recorded_not_as_zero() {
        use crate::snapshots::{SnapshotList, SnapshotRow};
        // Counts lost by an older migration (a usable snapshot), and those of
        // a cancelled scan: both are labelled unknown and hold no numbers.
        let erased = || {
            Some(diskdrift_core::walk::WalkReport {
                measurement: Some(Envelope::default()),
                ..Default::default()
            })
        };
        let mut legacy = meta("apfs");
        legacy.counts = erased();
        let mut cancelled = meta("apfs");
        cancelled.id = 2;
        cancelled.status = Status::Cancelled;
        cancelled.counts = erased();
        let mut measured = meta("apfs");
        measured.id = 3;
        measured.counts = Some(diskdrift_core::walk::WalkReport {
            entries: 0,
            inaccessible_dirs: 0,
            measurement: Some(Envelope::observed("filesystem", "scan_root", "walk")),
            ..Default::default()
        });
        let row = |meta: SnapshotMeta| SnapshotRow {
            meta,
            size_on_disk: 0,
            disk_name: None,
        };
        let list = SnapshotList {
            store_path: "target/store".into(),
            store_exists: true,
            store_bytes: 0,
            evidence_bytes: 0,
            snapshots: vec![row(legacy.clone()), row(cancelled), row(measured)],
            disk_count: 1,
            disk: None,
        };
        let text = snapshot_list(&list, SizeUnits::Decimal);
        let lines: Vec<&str> = text.lines().collect();
        let cells = |line: &str| {
            line.split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        // ID Name Started(2) Root Status Coverage... Entries Allocated Stored Kind
        let first = cells(lines[1]);
        assert_eq!(
            first[5..],
            ["PARTIAL", "partial", "-", "-", "0", "B", "full"],
            "{text}"
        );
        let second = cells(lines[2]);
        assert_eq!(
            second[5..],
            ["CANCELLED", "-", "-", "-", "0", "B", "-"],
            "{text}"
        );
        // A measured zero is still shown as zero.
        let third = cells(lines[3]);
        assert_eq!(
            third[7..13],
            ["(0", "unreadable", "dirs)", "0", "0", "B"],
            "{text}"
        );
        assert!(text.contains(UNRECORDED_COUNTS_NOTE), "{text}");
        let detail = snapshot_detail(&legacy).join(" ");
        assert!(detail.contains("count not recorded"), "{detail}");
    }

    #[test]
    fn renders_elevated_and_unresolved_roots_separately() {
        use crate::privilege_flow::ElevationPath;
        let o = full_outcome(Some(summary(ElevationPath::Elevated, &["/a", "/b"])));
        let text = scan_outcome(&o, SizeUnits::Decimal);
        assert!(
            text.contains(
                "  Elevation:   read-only scan of /\n  Inaccessible: 2\n               /a\n               /b\n"
            ),
            "{text}"
        );
        assert!(!text.contains("lower bound"), "{text}");
        assert!(!text.contains("more (see --json)"), "{text}");
    }

    #[test]
    fn caps_the_listed_unresolved_roots_at_twenty() {
        use crate::privilege_flow::ElevationPath;
        let paths: Vec<String> = (0..23).map(|i| format!("/d{i:02}")).collect();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let o = full_outcome(Some(summary(ElevationPath::Elevated, &refs)));
        let text = scan_outcome(&o, SizeUnits::Decimal);
        assert!(text.contains("  Inaccessible: 23\n"), "{text}");
        assert!(text.contains("               /d19\n"), "{text}");
        assert!(!text.contains("/d20"), "{text}");
        assert!(
            text.contains("               /d19\n               and 3 more (see --json)\n"),
            "{text}"
        );
    }

    #[test]
    fn renders_elevated_scan_without_unresolved_roots() {
        use crate::privilege_flow::ElevationPath;
        let text = scan_outcome(
            &full_outcome(Some(summary(ElevationPath::Elevated, &[]))),
            SizeUnits::Decimal,
        );
        assert!(
            text.contains("  Elevation:   read-only scan of /\n"),
            "{text}"
        );
        assert!(!text.contains("Inaccessible:"), "{text}");
    }

    #[test]
    fn renders_continue_as_lower_bound() {
        use crate::privilege_flow::ElevationPath;
        let text = scan_outcome(
            &full_outcome(Some(summary(ElevationPath::ContinuedWithoutElevation, &[]))),
            SizeUnits::Decimal,
        );
        assert!(
            text.contains(
                "  Elevation:   continued without elevated access: sizes are a lower bound\n"
            ),
            "{text}"
        );
        assert!(!text.contains("read-only scan"), "{text}");
    }

    #[test]
    fn normal_path_and_no_elevation_render_no_extra_line() {
        use crate::privilege_flow::ElevationPath;
        for e in [None, Some(summary(ElevationPath::Normal, &[]))] {
            let text = scan_outcome(&full_outcome(e), SizeUnits::Decimal);
            assert!(!text.contains("Elevation"), "{text}");
        }
    }

    #[test]
    fn non_apfs_partial_snapshot_uses_generic_permission_wording() {
        let text = snapshot_detail(&meta("ext4")).join("\n");
        assert!(!text.contains("Full Disk Access"), "{text}");
        assert!(text.contains("filesystem access"), "{text}");
    }

    #[test]
    fn apfs_partial_snapshot_keeps_full_disk_access_wording() {
        let text = snapshot_detail(&meta("apfs")).join("\n");
        assert!(text.contains("Full Disk Access"), "{text}");
    }

    #[test]
    fn damaged_snapshot_is_distinguished_from_an_incomplete_scan() {
        let mut snapshot = meta("apfs");
        snapshot.status = Status::Damaged;
        let text = snapshot_detail(&snapshot).join("\n");
        assert!(text.contains("Damaged"), "{text}");
        assert!(text.contains("cannot be browsed"), "{text}");
    }

    fn attempt(status: Status, entries: u64, error: Option<&str>) -> SnapshotMeta {
        let mut m = meta("apfs");
        m.id = 15;
        m.name = "2026-11-04T11-06-00".into();
        m.started_at = "2026-11-04T11:06:00+01:00".into();
        m.status = status;
        m.counts = Some(diskdrift_core::walk::WalkReport {
            entries,
            ..Default::default()
        });
        m.error = error.map(Into::into);
        m
    }

    #[test]
    fn last_attempt_says_what_became_of_it() {
        assert_eq!(
            last_attempt(&attempt(Status::Cancelled, 1_908_474, None)),
            "#15 2026-11-04 11:06 — cancelled after 1,908,474 entries; only its record is kept, no data"
        );
        assert_eq!(
            last_attempt(&attempt(Status::Cancelled, 0, None)),
            "#15 2026-11-04 11:06 — cancelled; only its record is kept, no data"
        );
        let mut failed = attempt(Status::Failed, 0, Some("invalid volume index 16"));
        failed.id = 13;
        failed.name = "auto-2026-11-04T10-02-00".into();
        failed.started_at = "2026-11-04T10:02:00+01:00".into();
        assert_eq!(
            last_attempt(&failed),
            "#13 2026-11-04 10:02 (background scan) — failed: invalid volume index 16; it holds no data"
        );
        assert!(
            last_attempt(&attempt(Status::Failed, 0, None))
                .ends_with("failed: no reason recorded; it holds no data")
        );
        let mut damaged = attempt(Status::Damaged, 10, Some("block 3: checksum mismatch"));
        damaged.name = "weekly".into();
        assert_eq!(
            last_attempt(&damaged),
            "#15 2026-11-04 11:06 “weekly” — damaged: block 3: checksum mismatch; its data cannot be used"
        );
        assert!(
            last_attempt(&attempt(Status::Damaged, 10, None))
                .ends_with("damaged: its data could not be validated; its data cannot be used")
        );
        assert!(last_attempt(&attempt(Status::InProgress, 0, None)).contains("not finished"));
    }

    #[test]
    fn cancelled_and_failed_summaries_say_what_was_kept() {
        let outcome = ScanOutcome {
            snapshot: attempt(Status::Cancelled, 1_908_474, None),
            cancelled: true,
            store_path: std::path::PathBuf::from("target/store"),
            store_bytes: 1,
            rebase: diskdrift_storage::Rebase::Nothing,
            rebase_error: None,
            disk: None,
            migration: diskdrift_storage::MigrationOutcome::V4Active,
            elevation: None,
        };
        let lines = scan_summary(&outcome, None, 0, SizeUnits::Decimal);
        assert_eq!(
            lines[0],
            "Scan of / cancelled after 1,908,474 entries: none of its data was kept."
        );
        assert!(
            lines[1].contains("#15 CANCELLED: a record only"),
            "{lines:?}"
        );
        assert!(
            lines[1].contains("Earlier scans are unchanged"),
            "{lines:?}"
        );
        let failed = scan_failed_summary("invalid volume index 16");
        assert_eq!(failed[0], "Scan failed: invalid volume index 16");
        assert!(failed[1].contains("No data of it was kept"), "{failed:?}");
    }

    #[test]
    fn cancelled_scan_text_includes_the_migration_notice() {
        let mut snapshot = meta("apfs");
        snapshot.status = Status::Cancelled;
        let outcome = ScanOutcome {
            snapshot,
            cancelled: true,
            store_path: std::path::PathBuf::from("target/store"),
            store_bytes: 1,
            rebase: diskdrift_storage::Rebase::Nothing,
            rebase_error: None,
            disk: None,
            migration: diskdrift_storage::MigrationOutcome::V4Active,
            elevation: None,
        };

        let text = scan_outcome(&outcome, SizeUnits::Decimal);

        assert!(text.contains("format v4 is active"), "{text}");
    }

    #[test]
    fn non_apfs_diff_uses_generic_available_space_wording() {
        let old = meta("ext4");
        let new = meta("ext4");
        let text = super::diff(
            &DiffResult {
                old,
                new,
                path: None,
                non_equivalent: None,
                space: Some(SpaceChange {
                    free_consumed_bytes: Some(1),
                    available_consumed_bytes: Some(1),
                    measurement: Envelope::default(),
                }),
                unreconciled_bytes: None,
                notes: Vec::new(),
                report: DiffReport::default(),
            },
            SizeUnits::Decimal,
            false,
            false,
        );
        assert!(!text.contains("Finder"), "{text}");
        assert!(!text.contains("purgeable"), "{text}");
        assert!(text.contains("OS-reported available space"), "{text}");
    }

    fn record(
        depth: u16,
        name: &str,
        kind: crate::core::record::Kind,
        size: u64,
    ) -> crate::core::record::Record {
        use crate::core::record::EntryFields;
        crate::core::record::Record {
            depth,
            name: diskdrift_core::native::NativeName::unix(name.as_bytes().to_vec()),
            kind,
            size,
            alloc: size,
            available: EntryFields::KIND
                .union(EntryFields::LOGICAL_SIZE)
                .union(EntryFields::ALLOCATED_SIZE),
            ..Default::default()
        }
    }

    #[test]
    fn known_zeros_and_absent_sides_are_not_unknown() {
        use crate::core::record::Kind::{Dir, File};
        let old = vec![
            record(0, "/r", Dir, 0),
            record(1, "gone", File, 4096),
            record(1, "kept", File, 10),
        ];
        let new = vec![
            record(0, "/r", Dir, 0),
            record(1, "kept", File, 10),
            record(1, "new", File, 8192),
        ];
        let report = diskdrift_core::diff::diff(
            diskdrift_core::testutil::boxed(old),
            diskdrift_core::testutil::boxed(new),
            diskdrift_core::diff::DiffOptions::default(),
        )
        .unwrap();
        let text = super::diff(
            &DiffResult {
                old: meta("apfs"),
                new: meta("apfs"),
                path: None,
                non_equivalent: None,
                space: None,
                unreconciled_bytes: None,
                notes: Vec::new(),
                report,
            },
            SizeUnits::Decimal,
            true,
            true,
        );
        // Nothing became or stopped being visible: a known 0 B, not unknown.
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains("4. Coverage changes 0 B / 0 B now visible: 0 entries"),
            "{text}"
        );
        assert!(text.contains("0 grew (+0 B), 0 shrank (-0 B)"), "{text}");
        // The added file did not exist before, the deleted one does not after.
        let row = |name: &str| {
            text.lines()
                .find(|l| l.ends_with(&format!("/r/{name}")))
                .unwrap_or_else(|| panic!("{name}: {text}"))
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert_eq!(row("new"), "+8.2 kB 0 B 8.2 kB new /r/new", "{text}");
        assert_eq!(row("gone"), "-4.1 kB 4.1 kB 0 B deleted /r/gone", "{text}");
        assert!(!text.contains("unknown /"), "{text}");
    }

    #[test]
    fn a_partly_known_tracked_change_is_shown_with_what_it_leaves_out() {
        let u = SizeUnits::Decimal;
        let cells = |change| tracked_change_cells(change, (100, 4196), "allocated size", u);
        let partial = |excluded, mounts| NetChange::Partial {
            known: 4096,
            excluded,
            mounts,
        };
        assert_eq!(
            cells(NetChange::Observed(4096)),
            ("+4.1 kB".into(), "100 B → 4.2 kB".into())
        );
        // The value cell itself says it is partial: what is left out can
        // move it either way, so it is not shown as a bound ("≥") either.
        assert_eq!(
            cells(partial(13, 13)),
            (
                "+4.1 kB (partial)".into(),
                "100 B → 4.2 kB, without 13 mount point(s) of other volumes, not scanned, whose allocated size is unknown".into()
            )
        );
        assert!(
            cells(partial(5, 2))
                .1
                .ends_with("without 5 entries whose allocated size is unknown (2 of them mount points of other volumes)")
        );
        assert_eq!(
            cells(NetChange::Unknown),
            ("unknown".into(), "unknown".into())
        );
    }

    #[test]
    fn grew_and_shrank_are_unknown_when_allocated_sizes_are_not_comparable() {
        let mut report = DiffReport::default();
        report.summary.unchanged = 1;
        let text = super::diff(
            &DiffResult {
                old: meta("apfs"),
                new: meta("apfs"),
                path: None,
                non_equivalent: None,
                space: None,
                unreconciled_bytes: None,
                notes: Vec::new(),
                report,
            },
            SizeUnits::Decimal,
            false,
            false,
        );
        assert!(
            text.contains("grew / shrank / changed same size: unknown"),
            "{text}"
        );
        assert!(!text.contains("0 grew"), "{text}");
    }
}
