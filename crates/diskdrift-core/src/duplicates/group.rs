use crate::record::{FileId, FileIdScheme, FileIdScope};
use std::cmp::Reverse;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeKey {
    pub size: u64,
    pub ordinal: u32,
    pub in_scope: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkKey {
    pub ordinal: u32,
    pub volume: u16,
    pub scheme: FileIdScheme,
    pub scope: FileIdScope,
    pub file_id: FileId,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CandidateIndex {
    pub groups: Vec<GroupEntry>,
    pub members: Vec<u32>,
    pub aliases: Vec<(u32, u32)>,
    pub outside_aliases: Vec<(u32, u32)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupEntry {
    pub size: u64,
    pub start: u32,
    pub len: u32,
}

/// Groups equal-sized file objects after collapsing stable hardlink identities.
pub fn group_by_size(mut keys: Vec<SizeKey>, mut links: Vec<LinkKey>) -> CandidateIndex {
    keys.sort_unstable_by_key(|key| key.ordinal);
    links.sort_unstable_by_key(|link| {
        (
            link.volume,
            scheme_code(link.scheme),
            scope_code(link.scope),
            link.file_id.high,
            link.file_id.low,
            link.ordinal,
        )
    });

    let mut aliases = Vec::new();
    let mut outside_aliases = Vec::new();
    let mut start = 0;
    while start < links.len() {
        let end = links[start..]
            .iter()
            .position(|link| !same_identity(link, &links[start]))
            .map_or(links.len(), |offset| start + offset);
        let run = &links[start..end];

        if run.len() > 1 && stable_identity(&run[0]) {
            // The first ordinal owns the identity, but a path-scoped result displays its
            // lowest in-scope alias instead.
            let representative = run.iter().find_map(|link| {
                key_index(&keys, link.ordinal)
                    .filter(|&index| keys[index].in_scope)
                    .map(|_| link.ordinal)
            });

            if let Some(representative) = representative {
                let mut hidden = 0;
                for link in run {
                    let Some(index) = key_index(&keys, link.ordinal) else {
                        continue;
                    };
                    if link.ordinal == representative {
                        continue;
                    }
                    if keys[index].in_scope {
                        aliases.push((representative, link.ordinal));
                    } else {
                        hidden += 1;
                    }
                    keys[index].size = 0;
                }
                if hidden > 0 {
                    outside_aliases.push((representative, hidden));
                }
            }
        }

        start = end;
    }

    keys.sort_unstable_by_key(|key| (Reverse(key.size), key.ordinal));

    let mut groups = Vec::new();
    let mut members = Vec::new();
    let mut start = 0;
    while start < keys.len() && keys[start].size > 0 {
        let size = keys[start].size;
        let end = keys[start..]
            .iter()
            .position(|key| key.size != size)
            .map_or(keys.len(), |offset| start + offset);
        let member_start = members.len();
        members.extend(
            keys[start..end]
                .iter()
                .filter(|key| key.in_scope)
                .map(|key| key.ordinal),
        );
        let len = members.len() - member_start;
        if len >= 2 {
            groups.push(GroupEntry {
                size,
                start: u32::try_from(member_start).expect("candidate index exceeds u32"),
                len: u32::try_from(len).expect("candidate group exceeds u32"),
            });
        } else {
            members.truncate(member_start);
        }
        start = end;
    }

    // Grouping no longer needs key size or scope, so reuse the input vector as an
    // ordinal-indexed member lookup without allocating another per-record vector.
    index_member_ordinals(&mut keys, &members);
    retain_member_indices(&mut aliases, &keys);
    retain_outside_aliases(&mut outside_aliases, &keys);
    aliases.sort_unstable();
    outside_aliases.sort_unstable();

    CandidateIndex {
        groups,
        members,
        aliases,
        outside_aliases,
    }
}

fn key_index(keys: &[SizeKey], ordinal: u32) -> Option<usize> {
    keys.binary_search_by_key(&ordinal, |key| key.ordinal).ok()
}

fn index_member_ordinals(keys: &mut [SizeKey], members: &[u32]) {
    keys.sort_unstable_by_key(|key| key.ordinal);
    for key in keys.iter_mut() {
        key.in_scope = false;
    }
    for (member, &ordinal) in members.iter().enumerate() {
        let index = key_index(keys, ordinal).expect("member ordinal missing from keys");
        keys[index].size = u64::try_from(member).expect("candidate member index exceeds u64");
        keys[index].in_scope = true;
    }
}

fn retain_member_indices(entries: &mut Vec<(u32, u32)>, keys: &[SizeKey]) {
    let mut write = 0;
    for read in 0..entries.len() {
        let (representative, value) = entries[read];
        let Some(index) = key_index(keys, representative).filter(|&index| keys[index].in_scope)
        else {
            continue;
        };
        entries[write] = (
            u32::try_from(keys[index].size).expect("candidate member index exceeds u32"),
            value,
        );
        write += 1;
    }
    entries.truncate(write);
}

fn retain_outside_aliases(entries: &mut Vec<(u32, u32)>, keys: &[SizeKey]) {
    let mut write = 0;
    for read in 0..entries.len() {
        let (representative, hidden) = entries[read];
        let Some(index) = key_index(keys, representative).filter(|&index| keys[index].in_scope)
        else {
            continue;
        };
        entries[write] = (
            u32::try_from(keys[index].size).expect("candidate member index exceeds u32"),
            hidden,
        );
        write += 1;
    }
    entries.truncate(write);
}

fn same_identity(left: &LinkKey, right: &LinkKey) -> bool {
    left.volume == right.volume
        && left.scheme == right.scheme
        && left.scope == right.scope
        && left.file_id == right.file_id
}

fn stable_identity(link: &LinkKey) -> bool {
    link.scheme != FileIdScheme::Unavailable && link.file_id != FileId::ZERO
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

#[cfg(test)]
mod tests {
    use super::{LinkKey, SizeKey, group_by_size, index_member_ordinals};
    use crate::record::{FileId, FileIdScheme, FileIdScope};
    use std::time::{Duration, Instant};

    fn key(size: u64, ordinal: u32, in_scope: bool) -> SizeKey {
        SizeKey {
            size,
            ordinal,
            in_scope,
        }
    }

    fn link(
        ordinal: u32,
        volume: u16,
        scheme: FileIdScheme,
        scope: FileIdScope,
        file_id: u64,
    ) -> LinkKey {
        LinkKey {
            ordinal,
            volume,
            scheme,
            scope,
            file_id: FileId {
                low: file_id,
                high: 0,
            },
        }
    }

    fn group_members(index: &super::CandidateIndex) -> Vec<(u64, Vec<u32>)> {
        index
            .groups
            .iter()
            .map(|group| {
                (
                    group.size,
                    index.members[group.start as usize..(group.start + group.len) as usize]
                        .to_vec(),
                )
            })
            .collect()
    }

    #[test]
    fn no_candidates_when_sizes_unique() {
        let index = group_by_size(
            vec![key(5, 0, true), key(9, 1, true), key(12, 2, true)],
            vec![],
        );

        assert!(index.groups.is_empty());
        assert!(index.members.is_empty());
    }

    #[test]
    fn zero_size_never_grouped() {
        let index = group_by_size(vec![key(0, 0, true), key(0, 1, true)], vec![]);

        assert!(index.groups.is_empty());
        assert!(index.members.is_empty());
    }

    #[test]
    fn group_of_three_ordered_by_size_desc_then_first_ordinal() {
        let index = group_by_size(
            vec![
                key(5, 0, true),
                key(9, 1, true),
                key(5, 2, true),
                key(9, 3, true),
                key(5, 4, true),
            ],
            vec![],
        );

        assert_eq!(
            group_members(&index),
            vec![(9, vec![1, 3]), (5, vec![0, 2, 4])]
        );
    }

    #[test]
    fn hardlinks_collapse_to_lowest_ordinal() {
        let index = group_by_size(
            vec![key(12, 2, true), key(12, 4, true), key(12, 7, true)],
            vec![
                link(2, 1, FileIdScheme::PosixInode64, FileIdScope::Volume, 10),
                link(7, 1, FileIdScheme::PosixInode64, FileIdScope::Volume, 10),
            ],
        );

        assert_eq!(group_members(&index), vec![(12, vec![2, 4])]);
        assert_eq!(index.aliases, vec![(0, 7)]);
        assert!(index.outside_aliases.is_empty());
    }

    #[test]
    fn hardlink_pair_alone_is_not_a_group() {
        let index = group_by_size(
            vec![key(12, 2, true), key(12, 7, true)],
            vec![
                link(2, 1, FileIdScheme::PosixInode64, FileIdScope::Volume, 10),
                link(7, 1, FileIdScheme::PosixInode64, FileIdScope::Volume, 10),
            ],
        );

        assert!(index.groups.is_empty());
        assert!(index.members.is_empty());
        assert!(index.aliases.is_empty());
    }

    #[test]
    fn unstable_unavailable_or_zero_file_ids_do_not_collapse() {
        let index = group_by_size(
            vec![key(12, 1, true), key(12, 2, true), key(12, 3, true)],
            vec![
                link(1, 1, FileIdScheme::Unavailable, FileIdScope::Volume, 10),
                link(2, 1, FileIdScheme::Unavailable, FileIdScope::Volume, 10),
                LinkKey {
                    ordinal: 3,
                    volume: 1,
                    scheme: FileIdScheme::PosixInode64,
                    scope: FileIdScope::Volume,
                    file_id: FileId::ZERO,
                },
            ],
        );

        assert_eq!(group_members(&index), vec![(12, vec![1, 2, 3])]);
    }

    #[test]
    fn different_scheme_or_scope_does_not_collapse() {
        let index = group_by_size(
            vec![key(12, 1, true), key(12, 2, true), key(12, 3, true)],
            vec![
                link(1, 1, FileIdScheme::PosixInode64, FileIdScope::Volume, 10),
                link(
                    2,
                    1,
                    FileIdScheme::WindowsFileId128,
                    FileIdScope::Volume,
                    10,
                ),
                link(
                    3,
                    1,
                    FileIdScheme::PosixInode64,
                    FileIdScope::Filesystem,
                    10,
                ),
            ],
        );

        assert_eq!(group_members(&index), vec![(12, vec![1, 2, 3])]);
    }

    #[test]
    fn scope_uses_lowest_in_scope_alias_as_representative() {
        let index = group_by_size(
            vec![
                key(12, 2, false),
                key(12, 4, true),
                key(12, 7, true),
                key(12, 9, true),
            ],
            vec![
                link(2, 1, FileIdScheme::PosixInode64, FileIdScope::Volume, 10),
                link(4, 1, FileIdScheme::PosixInode64, FileIdScope::Volume, 10),
                link(7, 1, FileIdScheme::PosixInode64, FileIdScope::Volume, 10),
            ],
        );

        assert_eq!(group_members(&index), vec![(12, vec![4, 9])]);
        assert_eq!(index.aliases, vec![(0, 7)]);
        assert_eq!(index.outside_aliases, vec![(0, 1)]);
    }

    #[test]
    fn scope_never_emits_outside_alias_ordinals() {
        let keys = vec![
            key(12, 1, false),
            key(12, 2, true),
            key(12, 3, true),
            key(12, 4, false),
            key(12, 5, true),
        ];
        let index = group_by_size(
            keys.clone(),
            vec![
                link(1, 1, FileIdScheme::PosixInode64, FileIdScope::Volume, 10),
                link(2, 1, FileIdScheme::PosixInode64, FileIdScope::Volume, 10),
                link(3, 1, FileIdScheme::PosixInode64, FileIdScope::Volume, 10),
            ],
        );

        for ordinal in index
            .members
            .iter()
            .copied()
            .chain(index.aliases.iter().map(|&(_, ordinal)| ordinal))
        {
            assert!(
                keys.iter()
                    .any(|candidate| candidate.ordinal == ordinal && candidate.in_scope),
                "outside ordinal {ordinal} was emitted"
            );
        }
    }

    #[test]
    fn ties_are_deterministic() {
        let keys = vec![
            key(12, 2, true),
            key(12, 4, true),
            key(12, 7, true),
            key(9, 8, true),
            key(9, 10, true),
        ];
        let links = vec![
            link(2, 1, FileIdScheme::PosixInode64, FileIdScope::Volume, 10),
            link(7, 1, FileIdScheme::PosixInode64, FileIdScope::Volume, 10),
        ];

        let ordered = group_by_size(keys.clone(), links.clone());
        let shuffled = group_by_size(
            vec![keys[3], keys[1], keys[4], keys[0], keys[2]],
            vec![links[1], links[0]],
        );

        assert_eq!(shuffled, ordered);
    }

    #[test]
    fn member_indices_reuse_keys_in_ordinal_order() {
        let mut keys = vec![key(12, 7, true), key(12, 2, true), key(12, 5, true)];

        index_member_ordinals(&mut keys, &[7, 2]);

        assert_eq!(
            keys.iter()
                .map(|key| (key.ordinal, key.size, key.in_scope))
                .collect::<Vec<_>>(),
            vec![(2, 1, true), (5, 12, false), (7, 0, true)]
        );
    }

    #[test]
    fn hardlink_heavy_aliases_are_indexed_without_quadratic_lookup() {
        const OBJECTS: u32 = 40_000;
        let mut keys = Vec::with_capacity((OBJECTS * 2) as usize);
        let mut links = Vec::with_capacity((OBJECTS * 2) as usize);
        for object in 0..OBJECTS {
            let owner = object * 2;
            let alias = owner + 1;
            keys.push(key(12, owner, true));
            keys.push(key(12, alias, true));
            links.push(link(
                owner,
                1,
                FileIdScheme::PosixInode64,
                FileIdScope::Volume,
                u64::from(object) + 1,
            ));
            links.push(link(
                alias,
                1,
                FileIdScheme::PosixInode64,
                FileIdScope::Volume,
                u64::from(object) + 1,
            ));
        }

        let started = Instant::now();
        let index = group_by_size(keys, links);

        assert_eq!(
            group_members(&index),
            vec![(12, (0..OBJECTS).map(|i| i * 2).collect())]
        );
        assert_eq!(index.aliases.len(), OBJECTS as usize);
        assert_eq!(index.aliases[0], (0, 1));
        assert_eq!(index.aliases.last(), Some(&(OBJECTS - 1, OBJECTS * 2 - 1)));
        assert!(index.outside_aliases.is_empty());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "hardlink alias indexing took {:?}",
            started.elapsed()
        );
    }
}
