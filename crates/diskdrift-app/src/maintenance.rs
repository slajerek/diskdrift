//! Notices about store maintenance that runs inside a command: the one-time
//! repair of snapshot metadata written by an older DiskDrift version, which
//! runs under the first writer lock and reads every legacy snapshot of a
//! disk. The CLI prints these notices and the TUI shows them; both only
//! display the text built here.

use crate::storage::{RepairEvent, RepairEventKind, RepairObserver, observe_repairs};

/// Keeps the notices flowing until dropped.
pub struct Notices {
    _observer: RepairObserver,
}

/// Calls `show` with the text of every store-maintenance notice of this
/// process (from whichever thread takes the writer lock), until the returned
/// guard is dropped.
pub fn notices(show: impl Fn(String) + Send + Sync + 'static) -> Notices {
    Notices {
        _observer: observe_repairs(move |event| show(repair_notice(event))),
    }
}

/// The text of a repair event.
pub fn repair_notice(event: &RepairEvent) -> String {
    match &event.kind {
        RepairEventKind::Started { snapshots } => format!(
            "Repairing snapshot metadata from an older DiskDrift version ({} snapshot(s)). This happens once and reads their stored records; it can take a minute…",
            snapshots.len()
        ),
        RepairEventKind::Skipped {
            id,
            reason,
            retries_left,
        } => {
            let next = if *retries_left > 0 {
                "The next command that changes the store tries again.".to_string()
            } else {
                format!(
                    "It is not tried again; delete {} to try again.",
                    event
                        .store
                        .join(crate::storage::store::REPAIR_LEDGER_FILE)
                        .display()
                )
            };
            format!("Snapshot {id} was left as it is: {reason}. {next}")
        }
        RepairEventKind::Damaged { id, reason } => format!(
            "Snapshot {id} is now DAMAGED: its stored data is corrupt ({reason}). Its data file is kept; its previous status is in its error text."
        ),
        RepairEventKind::Warning(text) => format!("Snapshot metadata repair: {text}"),
        RepairEventKind::Finished { rewritten } => {
            format!(
                "Snapshot metadata repair finished ({rewritten} metadata document(s) rewritten)."
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn event(kind: RepairEventKind) -> RepairEvent {
        RepairEvent {
            store: PathBuf::from("/s"),
            kind,
        }
    }

    #[test]
    #[cfg(unix)]
    fn repair_notices_say_what_happens_and_what_comes_next() {
        assert!(
            repair_notice(&event(RepairEventKind::Started {
                snapshots: vec![1, 3]
            }))
            .starts_with(
                "Repairing snapshot metadata from an older DiskDrift version (2 snapshot(s))"
            )
        );
        let skipped = |retries_left| {
            repair_notice(&event(RepairEventKind::Skipped {
                id: 6,
                reason: "its stored data could not be read: Input/output error".into(),
                retries_left,
            }))
        };
        assert_eq!(
            skipped(2),
            "Snapshot 6 was left as it is: its stored data could not be read: Input/output error. The next command that changes the store tries again."
        );
        assert!(skipped(0).ends_with("delete /s/legacy-repair.json to try again."));
        assert!(
            repair_notice(&event(RepairEventKind::Damaged {
                id: 1,
                reason: "checksum mismatch".into()
            }))
            .contains("DAMAGED")
        );
    }
}
