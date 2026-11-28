use crate::app::{BrowseData, BrowseSource};
use diskdrift_app::core::browse::{DiffChild, DiffListing, Listing};
use diskdrift_app::core::measurement::Envelope;
use diskdrift_app::core::native::NativePath;
use diskdrift_app::core::walk::{WalkIssue, WalkReport};
use diskdrift_app::storage::meta::{Provenance, VolumeDescriptor};
use diskdrift_app::storage::{ScanOptions, SnapshotMeta, SpaceSample, StorageInfo, VolumeIdentity};
use std::collections::HashMap;
use std::mem::{size_of, size_of_val};
use std::path::PathBuf;

const MB: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BrowseKey {
    pub source: BrowseSource,
    pub path: PathBuf,
}

struct Entry {
    data: BrowseData,
    bytes: usize,
    sel: usize,
    last_used: usize,
}

pub struct BrowseCache {
    budget: usize,
    used: usize,
    tick: usize,
    entries: HashMap<BrowseKey, Entry>,
}

impl BrowseCache {
    pub fn new(budget_mb: usize) -> Self {
        Self {
            budget: budget_bytes(budget_mb),
            used: 0,
            tick: 0,
            entries: HashMap::new(),
        }
    }

    pub fn set_budget(&mut self, budget_mb: usize) {
        self.budget = budget_bytes(budget_mb);
        self.evict(None);
    }

    pub fn get(&mut self, key: &BrowseKey) -> Option<(BrowseData, usize)> {
        let last_used = self.next_tick();
        self.entries.get_mut(key).map(|entry| {
            entry.last_used = last_used;
            (entry.data.clone(), entry.sel)
        })
    }

    pub fn insert(&mut self, key: BrowseKey, data: BrowseData, sel: usize) {
        let last_used = self.next_tick();
        if let Some(old) = self.entries.remove(&key) {
            self.used = self.used.saturating_sub(old.bytes);
        }

        let bytes = entry_bytes(&key, &data);
        if self.budget == 0 || bytes > self.budget {
            return;
        }

        self.used = self.used.saturating_add(bytes);
        self.entries.insert(
            key.clone(),
            Entry {
                data,
                bytes,
                sel,
                last_used,
            },
        );
        self.evict(Some(&key));
    }

    pub fn remember_sel(&mut self, key: &BrowseKey, sel: usize) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.sel = sel;
        }
    }

    pub fn clear(&mut self) {
        self.entries = HashMap::new();
        self.used = 0;
    }

    pub fn used_bytes(&self) -> usize {
        self.used
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn next_tick(&mut self) -> usize {
        self.tick = self.tick.saturating_add(1);
        self.tick
    }

    fn evict(&mut self, protected: Option<&BrowseKey>) {
        let mut evicted = 0;
        while self.used > self.budget {
            let oldest = self
                .entries
                .iter()
                .filter(|(key, _)| protected.is_none_or(|protected| *key != protected))
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone());
            let Some(key) = oldest else {
                break;
            };
            if let Some(entry) = self.entries.remove(&key) {
                self.used = self.used.saturating_sub(entry.bytes);
                evicted += 1;
            }
        }
        if self.entries.is_empty() {
            self.entries = HashMap::new();
        } else if evicted >= 8 && evicted >= self.entries.len() {
            // Reclaim a table made disproportionate by a major budget reduction.
            self.entries.shrink_to_fit();
        }
    }
}

pub fn approx_bytes(data: &BrowseData) -> usize {
    let payload = match data {
        BrowseData::Snapshot(result) => size_of_val(result.as_ref())
            .saturating_add(snapshot_meta_bytes(&result.snapshot))
            .saturating_add(path_buf_bytes(&result.path))
            .saturating_add(listing_bytes(&result.listing)),
        BrowseData::Diff(result) => size_of_val(result.as_ref())
            .saturating_add(snapshot_meta_bytes(&result.old))
            .saturating_add(snapshot_meta_bytes(&result.new))
            .saturating_add(path_buf_bytes(&result.path))
            .saturating_add(diff_listing_bytes(&result.listing)),
    };
    size_of::<BrowseData>()
        .saturating_add(512)
        .saturating_add(payload)
}

fn entry_bytes(key: &BrowseKey, data: &BrowseData) -> usize {
    approx_bytes(data)
        .saturating_add(path_buf_bytes(&key.path))
        // HashMap reserves spare buckets; approximate that capacity and its
        // control byte alongside each stored key/value slot.
        .saturating_add(
            size_of::<(BrowseKey, Entry)>()
                .saturating_mul(8)
                .saturating_div(7)
                .saturating_add(1),
        )
}

fn listing_bytes(listing: &Listing) -> usize {
    listing
        .items
        .capacity()
        .saturating_mul(size_of::<diskdrift_app::core::browse::Child>())
        .saturating_add(listing.items.iter().fold(0, |bytes, child| {
            bytes.saturating_add(native_path_bytes(&child.path))
        }))
        .saturating_add(
            listing
                .dir
                .as_ref()
                .map(|child| native_path_bytes(&child.path))
                .unwrap_or(0),
        )
}

fn diff_listing_bytes(listing: &DiffListing) -> usize {
    listing
        .items
        .capacity()
        .saturating_mul(size_of::<DiffChild>())
        .saturating_add(listing.items.iter().fold(0, |bytes, child| {
            bytes.saturating_add(native_path_bytes(&child.path))
        }))
        .saturating_add(
            listing
                .dir
                .as_ref()
                .map(|child| native_path_bytes(&child.path))
                .unwrap_or(0),
        )
}

fn snapshot_meta_bytes(meta: &SnapshotMeta) -> usize {
    string_bytes(&meta.name)
        .saturating_add(string_bytes(&meta.root))
        .saturating_add(
            meta.root_native
                .as_ref()
                .map_or(0, |root| native_path_bytes(&root.path)),
        )
        .saturating_add(option_string_bytes(meta.disk.as_ref()))
        .saturating_add(option_string_bytes(meta.root_in_volume.as_ref()))
        .saturating_add(
            meta.root_in_volume_native
                .as_ref()
                .map_or(0, native_path_bytes),
        )
        .saturating_add(string_bytes(&meta.started_at))
        .saturating_add(option_string_bytes(meta.finished_at.as_ref()))
        .saturating_add(volume_identity_bytes(&meta.volume))
        .saturating_add(
            meta.volumes
                .capacity()
                .saturating_mul(size_of::<VolumeDescriptor>()),
        )
        .saturating_add(meta.volumes.iter().fold(0, |bytes, volume| {
            bytes.saturating_add(volume_descriptor_bytes(volume))
        }))
        .saturating_add(scan_options_bytes(&meta.options))
        .saturating_add(meta.space_before.as_ref().map_or(0, space_sample_bytes))
        .saturating_add(meta.space_after.as_ref().map_or(0, space_sample_bytes))
        .saturating_add(storage_info_bytes(&meta.storage))
        .saturating_add(meta.counts.as_ref().map_or(0, walk_report_bytes))
        .saturating_add(option_string_bytes(meta.error.as_ref()))
        .saturating_add(string_bytes(&meta.diskdrift_version))
}

fn volume_identity_bytes(volume: &VolumeIdentity) -> usize {
    option_string_bytes(volume.uuid.as_ref())
        .saturating_add(option_string_bytes(volume.name.as_ref()))
        .saturating_add(string_bytes(&volume.fs_type))
        .saturating_add(string_bytes(&volume.mount_point))
        .saturating_add(
            volume
                .descriptor
                .as_ref()
                .map_or(0, volume_descriptor_bytes),
        )
}

fn volume_descriptor_bytes(volume: &VolumeDescriptor) -> usize {
    string_bytes(&volume.platform)
        .saturating_add(native_path_bytes(&volume.identity))
        .saturating_add(string_bytes(&volume.identity_strength))
        .saturating_add(native_path_bytes(&volume.mount_key))
        .saturating_add(
            volume
                .aliases
                .capacity()
                .saturating_mul(size_of::<NativePath>()),
        )
        .saturating_add(volume.aliases.iter().fold(0, |bytes, alias| {
            bytes.saturating_add(native_path_bytes(alias))
        }))
        .saturating_add(provenance_bytes(&volume.allocation_provenance))
        .saturating_add(provenance_bytes(&volume.provenance))
}

fn provenance_bytes(provenance: &Provenance) -> usize {
    match provenance {
        Provenance::Observed(value) | Provenance::Estimated(value) => string_bytes(value),
        Provenance::Unknown => 0,
    }
}

fn scan_options_bytes(options: &ScanOptions) -> usize {
    options
        .exclude
        .capacity()
        .saturating_mul(size_of::<String>())
        .saturating_add(options.exclude.iter().fold(0, |bytes, excluded| {
            bytes.saturating_add(string_bytes(excluded))
        }))
        .saturating_add(string_bytes(&options.lister))
}

fn space_sample_bytes(sample: &SpaceSample) -> usize {
    option_string_bytes(sample.domain.as_ref())
        .saturating_add(option_string_bytes(sample.scope.as_ref()))
        .saturating_add(option_string_bytes(sample.observed_at.as_ref()))
        .saturating_add(option_string_bytes(sample.provenance.as_ref()))
}

fn storage_info_bytes(storage: &StorageInfo) -> usize {
    option_string_bytes(storage.stem.as_ref())
        .saturating_add(option_string_bytes(storage.data_file.as_ref()))
}

fn walk_report_bytes(report: &WalkReport) -> usize {
    report
        .issues
        .capacity()
        .saturating_mul(size_of::<WalkIssue>())
        .saturating_add(report.issues.iter().fold(0, |bytes, issue| {
            bytes.saturating_add(walk_issue_bytes(issue))
        }))
        .saturating_add(
            report
                .inaccessible_roots
                .capacity()
                .saturating_mul(size_of::<WalkIssue>()),
        )
        .saturating_add(report.inaccessible_roots.iter().fold(0, |bytes, issue| {
            bytes.saturating_add(walk_issue_bytes(issue))
        }))
        .saturating_add(report.devices.capacity().saturating_mul(size_of::<u64>()))
        .saturating_add(report.measurement.as_ref().map_or(0, envelope_bytes))
}

fn walk_issue_bytes(issue: &WalkIssue) -> usize {
    string_bytes(&issue.path)
        .saturating_add(string_bytes(&issue.message))
        .saturating_add(native_path_bytes(&issue.native_path))
        .saturating_add(option_string_bytes(issue.os_error_kind.as_ref()))
        .saturating_add(issue.volume_key.as_ref().map_or(0, native_path_bytes))
}

fn envelope_bytes(envelope: &Envelope) -> usize {
    option_string_bytes(envelope.domain.as_ref())
        .saturating_add(option_string_bytes(envelope.scope.as_ref()))
        .saturating_add(option_string_bytes(envelope.observed_at.as_ref()))
        .saturating_add(option_string_bytes(envelope.provenance.as_ref()))
}

fn budget_bytes(budget_mb: usize) -> usize {
    budget_mb.saturating_mul(MB)
}

fn native_path_bytes(path: &NativePath) -> usize {
    match path {
        NativePath::Unix(bytes) => bytes.capacity(),
        NativePath::Windows(units) => units.capacity().saturating_mul(size_of::<u16>()),
    }
}

fn path_buf_bytes(path: &std::path::Path) -> usize {
    path.as_os_str().as_encoded_bytes().len()
}

fn string_bytes(value: &String) -> usize {
    value.capacity()
}

fn option_string_bytes(value: Option<&String>) -> usize {
    value.map_or(0, string_bytes)
}

#[cfg(test)]
mod tests {
    use super::{BrowseCache, BrowseKey, approx_bytes};
    use crate::app::tests::browse_listing;
    use crate::app::{BrowseData, BrowseSource};
    use diskdrift_app::core::native::{NativePath, NativeRoot};
    use std::path::PathBuf;

    const MB: usize = 1024 * 1024;

    fn key(source: BrowseSource, path: &str) -> BrowseKey {
        BrowseKey {
            source,
            path: PathBuf::from(path),
        }
    }

    fn large_listing(tag: &str, path_bytes: usize) -> crate::app::BrowseData {
        let path = format!("/r/{tag}{}", "x".repeat(path_bytes));
        browse_listing("/r", &path, &[("child", true)])
    }

    fn metadata_and_directory_payload(bytes: usize) -> BrowseData {
        let mut data = browse_listing("/r", "/r", &[]);
        let BrowseData::Snapshot(result) = &mut data else {
            unreachable!();
        };
        let payload = "x".repeat(bytes);
        result.snapshot.name = payload.clone();
        result.snapshot.root = payload.clone();
        result.snapshot.root_native = Some(NativeRoot::posix(vec![b'x'; bytes]));
        result.snapshot.disk = Some(payload.clone());
        result.snapshot.root_in_volume = Some(payload.clone());
        result.snapshot.root_in_volume_native = Some(NativePath::unix(vec![b'x'; bytes]));
        result.snapshot.started_at = payload.clone();
        result.snapshot.finished_at = Some(payload.clone());
        result.snapshot.error = Some(payload.clone());
        result.snapshot.diskdrift_version = payload;
        result.path = PathBuf::from(format!("/r/{}", "x".repeat(bytes)));
        result.listing.dir.as_mut().unwrap().path = NativePath::unix(vec![b'x'; bytes]);
        data
    }

    fn fill_cache(cache: &mut BrowseCache) {
        for id in 0..16 {
            cache.insert(
                key(BrowseSource::Snapshot(id), &format!("/r/{id}")),
                large_listing(&id.to_string(), 240_000),
                0,
            );
        }
    }

    #[test]
    fn miss_then_hit_returns_the_listing_and_cursor() {
        let key = key(BrowseSource::Snapshot(1), "/r");
        let mut cache = BrowseCache::new(1);

        assert!(cache.get(&key).is_none());
        cache.insert(key.clone(), browse_listing("/r", "/r", &[("a", true)]), 3);

        let (data, sel) = cache.get(&key).expect("cached listing");
        assert_eq!(data.len(), 1);
        assert_eq!(sel, 3);
    }

    #[test]
    fn zero_budget_does_not_store_entries() {
        let key = key(BrowseSource::Snapshot(1), "/r");
        let mut cache = BrowseCache::new(0);

        cache.insert(key.clone(), browse_listing("/r", "/r", &[]), 0);

        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.used_bytes(), 0);
        assert!(cache.get(&key).is_none());
    }

    #[test]
    fn recently_used_entry_survives_lru_eviction() {
        let a = large_listing("a", 240_000);
        let b = large_listing("b", 240_000);
        let c = large_listing("c", 240_000);
        assert!(approx_bytes(&a) <= MB);
        assert!(approx_bytes(&b) <= MB);
        assert!(approx_bytes(&c) <= MB);
        assert!(approx_bytes(&a) + approx_bytes(&b) + approx_bytes(&c) > 2 * MB);
        let a_key = key(BrowseSource::Snapshot(1), "/r/a");
        let b_key = key(BrowseSource::Snapshot(2), "/r/b");
        let c_key = key(BrowseSource::Snapshot(3), "/r/c");
        let mut cache = BrowseCache::new(2);

        cache.insert(a_key.clone(), a, 0);
        cache.insert(b_key.clone(), b, 0);
        assert!(cache.get(&a_key).is_some());
        cache.insert(c_key.clone(), c, 0);

        assert!(cache.get(&a_key).is_some());
        assert!(cache.get(&b_key).is_none());
        assert!(cache.get(&c_key).is_some());
    }

    #[test]
    fn lowering_the_budget_evicts_immediately() {
        let a = large_listing("a", 240_000);
        let b = large_listing("b", 240_000);
        assert!(approx_bytes(&a) <= MB);
        assert!(approx_bytes(&b) <= MB);
        let a_key = key(BrowseSource::Snapshot(1), "/r/a");
        let b_key = key(BrowseSource::Snapshot(2), "/r/b");
        let mut cache = BrowseCache::new(2);
        cache.insert(a_key.clone(), a, 0);
        cache.insert(b_key.clone(), b, 0);

        cache.set_budget(1);

        assert!(cache.used_bytes() <= MB);
        assert_eq!(cache.len(), 1);
        assert!(cache.get(&a_key).is_none());
        assert!(cache.get(&b_key).is_some());
    }

    #[test]
    fn oversize_entry_is_not_stored() {
        let key = key(BrowseSource::Snapshot(1), "/r");
        let data = large_listing("oversize", 1_100_000);
        assert!(approx_bytes(&data) > MB);
        let mut cache = BrowseCache::new(1);

        cache.insert(key.clone(), data, 0);

        assert_eq!(cache.len(), 0);
        assert_eq!(cache.used_bytes(), 0);
        assert!(cache.get(&key).is_none());
    }

    #[test]
    fn metadata_and_directory_payload_over_budget_is_not_cached() {
        let data = metadata_and_directory_payload(128 * 1024);
        assert!(approx_bytes(&data) > MB);
        let key = key(BrowseSource::Snapshot(1), "/r");
        let mut cache = BrowseCache::new(1);

        cache.insert(key.clone(), data, 0);

        assert!(cache.is_empty());
        assert!(cache.get(&key).is_none());
    }

    #[test]
    fn large_cache_key_counts_against_the_budget() {
        let key = key(BrowseSource::Snapshot(1), &format!("/r/{}", "x".repeat(MB)));
        let mut cache = BrowseCache::new(1);

        cache.insert(key.clone(), browse_listing("/r", "/r", &[]), 0);

        assert!(cache.is_empty());
        assert!(cache.get(&key).is_none());
    }

    #[test]
    fn replacing_an_entry_updates_used_bytes() {
        let key = key(BrowseSource::Snapshot(1), "/r");
        let first = browse_listing("/r", "/r", &[("a", true)]);
        let replacement = browse_listing("/r", "/r", &[("a", true), ("b", true)]);
        let replacement_bytes = approx_bytes(&replacement);
        let mut cache = BrowseCache::new(16);

        cache.insert(key.clone(), first, 0);
        let first_used = cache.used_bytes();
        cache.insert(key, replacement, 1);

        assert_eq!(cache.len(), 1);
        assert!(cache.used_bytes() > replacement_bytes);
        assert!(cache.used_bytes() < first_used.saturating_add(replacement_bytes));
    }

    #[test]
    fn remembers_the_cursor_for_a_cached_level() {
        let key = key(BrowseSource::Snapshot(1), "/r");
        let mut cache = BrowseCache::new(1);
        cache.insert(key.clone(), browse_listing("/r", "/r", &[("a", true)]), 1);

        cache.remember_sel(&key, 7);

        assert_eq!(cache.get(&key).map(|(_, sel)| sel), Some(7));
    }

    #[test]
    fn clear_removes_all_entries_and_their_accounted_bytes() {
        let key = key(BrowseSource::Snapshot(1), "/r");
        let mut cache = BrowseCache::new(1);
        cache.insert(key.clone(), browse_listing("/r", "/r", &[("a", true)]), 0);

        cache.clear();

        assert!(cache.is_empty());
        assert_eq!(cache.used_bytes(), 0);
        assert!(cache.get(&key).is_none());
    }

    #[test]
    fn clearing_or_evicting_releases_grown_map_capacity() {
        let mut cache = BrowseCache::new(16);
        fill_cache(&mut cache);
        assert!(cache.entries.capacity() > 16);

        cache.set_budget(1);

        assert_eq!(cache.len(), 1);
        assert!(cache.used_bytes() <= MB);
        assert!(cache.entries.capacity() <= 3);

        cache.set_budget(16);
        fill_cache(&mut cache);
        assert!(cache.entries.capacity() > 16);

        cache.clear();

        assert!(cache.is_empty());
        assert_eq!(cache.used_bytes(), 0);
        assert_eq!(cache.entries.capacity(), 0);
    }

    #[test]
    fn approximation_grows_with_result_rows_and_native_path_length() {
        let empty = browse_listing("/r", "/r", &[]);
        let one_row = browse_listing("/r", "/r", &[("a", true)]);
        let long_path = large_listing("long", 10_000);

        assert!(approx_bytes(&one_row) > approx_bytes(&empty));
        assert!(approx_bytes(&long_path) > approx_bytes(&one_row));
    }

    #[test]
    fn snapshot_and_diff_sources_with_the_same_path_are_distinct() {
        let path = PathBuf::from("/r");
        let snapshot = BrowseKey {
            source: BrowseSource::Snapshot(2),
            path: path.clone(),
        };
        let diff = BrowseKey {
            source: BrowseSource::Diff { old: 1, new: 2 },
            path,
        };

        assert_ne!(snapshot, diff);
    }
}
