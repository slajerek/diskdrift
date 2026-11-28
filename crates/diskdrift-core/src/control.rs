//! Walk control: stopping a walk, and parking it in place at the first access
//! denial until an orchestrator decides to resume, abandon or cancel it.

use crate::walk::WalkIssue;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};

/// What the walker asks of its controller.
pub trait WalkControl: Sync {
    /// True once the walk should stop; the walk then reports `cancelled`.
    fn is_stopped(&self) -> bool;
    /// Blocks while the walk is paused.
    fn park_if_paused(&self);
    /// Called for every directory the walk could not list.
    fn on_inaccessible_root(&self, issue: &WalkIssue);
}

/// A plain cancel flag: never pauses.
impl WalkControl for AtomicBool {
    fn is_stopped(&self) -> bool {
        self.load(Ordering::Relaxed)
    }

    fn park_if_paused(&self) {}

    fn on_inaccessible_root(&self, _issue: &WalkIssue) {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlState {
    Running,
    Paused,
    /// The walk was stopped to be replaced (for example by an elevated scan).
    Abandoned,
    UserCancelled,
}

/// What `wait_for_pause_or_finish` observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlEvent {
    Paused,
    Finished,
}

#[derive(Debug)]
struct Inner {
    state: ControlState,
    armed: bool,
    first: Option<WalkIssue>,
    finished: bool,
}

/// Shared between the walk thread and an orchestrator. All state lives under
/// one mutex; every change notifies the one condvar, so neither a pause nor
/// the walk's completion can be missed by a waiter.
///
/// `running` mirrors `state == Running`, written under the mutex on every
/// transition, so the walker's per-entry checks skip the mutex while the
/// scan simply runs. Waits still use only the mutex and condvar.
#[derive(Debug)]
pub struct ScanControl {
    inner: Mutex<Inner>,
    changed: Condvar,
    running: AtomicU8,
}

const RUNNING: u8 = 1;
const NOT_RUNNING: u8 = 0;

impl Default for ScanControl {
    fn default() -> Self {
        Self::new()
    }
}

impl ScanControl {
    /// A running, unarmed control: it never pauses until armed.
    pub fn new() -> Self {
        ScanControl {
            inner: Mutex::new(Inner {
                state: ControlState::Running,
                armed: false,
                first: None,
                finished: false,
            }),
            changed: Condvar::new(),
            running: AtomicU8::new(RUNNING),
        }
    }

    /// Changes the state and its lock-free mirror; the caller holds the lock.
    fn set_state(&self, inner: &mut Inner, state: ControlState) {
        inner.state = state;
        let mirror = if state == ControlState::Running {
            RUNNING
        } else {
            NOT_RUNNING
        };
        self.running.store(mirror, Ordering::Release);
    }

    /// The fast path: true while the state is plainly `Running`.
    fn plainly_running(&self) -> bool {
        self.running.load(Ordering::Acquire) == RUNNING
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic while holding the lock cannot leave `Inner` half-updated, so
        // a poisoned lock is still usable (and `FinishGuard` must work during
        // unwinding).
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Makes the first inaccessible root pause the walk.
    pub fn arm_pause_on_first_denial(&self) {
        self.lock().armed = true;
    }

    pub fn state(&self) -> ControlState {
        self.lock().state
    }

    /// The denial that paused the walk, if one did.
    pub fn first_denial(&self) -> Option<WalkIssue> {
        self.lock().first.clone()
    }

    /// Lets a paused walk continue.
    pub fn resume(&self) {
        let mut inner = self.lock();
        if inner.state == ControlState::Paused {
            self.set_state(&mut inner, ControlState::Running);
            self.changed.notify_all();
        }
    }

    /// Stops the walk so it can be replaced. Final: a later `cancel` is ignored.
    pub fn abandon(&self) {
        let mut inner = self.lock();
        if matches!(inner.state, ControlState::Running | ControlState::Paused) {
            self.set_state(&mut inner, ControlState::Abandoned);
            self.changed.notify_all();
        }
    }

    /// Stops the walk at the user's request, releasing it if parked.
    pub fn cancel(&self) {
        let mut inner = self.lock();
        if matches!(inner.state, ControlState::Running | ControlState::Paused) {
            self.set_state(&mut inner, ControlState::UserCancelled);
            self.changed.notify_all();
        }
    }

    /// Records that the walk has returned (or unwound).
    pub fn mark_finished(&self) {
        self.lock().finished = true;
        self.changed.notify_all();
    }

    /// Held by the walk thread; marks the walk finished when dropped, panics included.
    pub fn finish_guard(&self) -> FinishGuard<'_> {
        FinishGuard { control: self }
    }

    /// Blocks until the walk is paused or has finished. A finish takes
    /// precedence, and one that happened before the call returns at once.
    pub fn wait_for_pause_or_finish(&self) -> ControlEvent {
        let mut inner = self.lock();
        loop {
            if inner.finished {
                return ControlEvent::Finished;
            }
            if inner.state == ControlState::Paused {
                return ControlEvent::Paused;
            }
            inner = self.changed.wait(inner).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl WalkControl for ScanControl {
    fn is_stopped(&self) -> bool {
        if self.plainly_running() {
            return false;
        }
        matches!(
            self.state(),
            ControlState::Abandoned | ControlState::UserCancelled
        )
    }

    fn park_if_paused(&self) {
        if self.plainly_running() {
            return;
        }
        let mut inner = self.lock();
        while inner.state == ControlState::Paused {
            inner = self.changed.wait(inner).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn on_inaccessible_root(&self, issue: &WalkIssue) {
        let mut inner = self.lock();
        if inner.armed && inner.state == ControlState::Running {
            self.set_state(&mut inner, ControlState::Paused);
            inner.first = Some(issue.clone());
            inner.armed = false;
            self.changed.notify_all();
        }
    }
}

/// Calls `ScanControl::mark_finished` on drop.
pub struct FinishGuard<'a> {
    control: &'a ScanControl,
}

impl Drop for FinishGuard<'_> {
    fn drop(&mut self) {
        self.control.mark_finished();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::walk::IssueKind;
    use std::sync::Arc;
    use std::time::Duration;

    fn issue(path: &str) -> WalkIssue {
        WalkIssue {
            kind: IssueKind::PermissionDenied,
            path: path.to_string(),
            message: "denied".to_string(),
            native_path: Default::default(),
            os_error_kind: None,
            os_error_code: None,
            volume_key: None,
        }
    }

    #[test]
    fn fast_path_mirror_follows_every_transition() {
        let c = ScanControl::new();
        assert!(c.plainly_running() && !c.is_stopped());
        c.arm_pause_on_first_denial();
        c.on_inaccessible_root(&issue("/a"));
        assert!(!c.plainly_running() && !c.is_stopped());
        c.resume();
        assert!(c.plainly_running() && !c.is_stopped());
        c.park_if_paused();
        c.cancel();
        assert!(!c.plainly_running() && c.is_stopped());
        c.park_if_paused();
        let abandoned = ScanControl::new();
        abandoned.abandon();
        assert!(!abandoned.plainly_running() && abandoned.is_stopped());
    }

    #[test]
    fn pause_happens_once_and_only_when_armed() {
        let c = ScanControl::new();
        c.arm_pause_on_first_denial();
        c.on_inaccessible_root(&issue("/a"));
        assert_eq!(c.state(), ControlState::Paused);
        assert_eq!(c.first_denial().unwrap().path, "/a");
        c.resume();
        c.on_inaccessible_root(&issue("/b"));
        assert_eq!(c.state(), ControlState::Running);
        let unarmed = ScanControl::new();
        unarmed.on_inaccessible_root(&issue("/a"));
        assert_eq!(unarmed.state(), ControlState::Running);
    }

    #[test]
    fn cancel_wins_over_a_later_pause_and_releases_a_parked_thread() {
        let c = Arc::new(ScanControl::new());
        c.arm_pause_on_first_denial();
        c.on_inaccessible_root(&issue("/a"));
        let t = {
            let c = c.clone();
            std::thread::spawn(move || c.park_if_paused())
        };
        c.cancel();
        t.join().unwrap();
        assert_eq!(c.state(), ControlState::UserCancelled);
        c.on_inaccessible_root(&issue("/b"));
        assert_eq!(c.state(), ControlState::UserCancelled);
        assert!(c.is_stopped());
    }

    #[test]
    fn abandon_stops_the_walk_and_is_distinguishable() {
        let c = ScanControl::new();
        c.arm_pause_on_first_denial();
        c.on_inaccessible_root(&issue("/a"));
        c.abandon();
        assert!(c.is_stopped());
        assert_eq!(c.state(), ControlState::Abandoned);
    }

    #[test]
    fn abandoned_is_final() {
        let c = ScanControl::new();
        c.abandon();
        c.cancel();
        c.resume();
        assert_eq!(c.state(), ControlState::Abandoned);
    }

    #[test]
    fn finish_wakes_a_waiter_that_never_saw_a_pause() {
        let c = Arc::new(ScanControl::new());
        c.arm_pause_on_first_denial();
        let t = {
            let c = c.clone();
            std::thread::spawn(move || c.wait_for_pause_or_finish())
        };
        std::thread::sleep(Duration::from_millis(50)); // the waiter is asleep first
        {
            let _g = c.finish_guard();
        }
        assert_eq!(t.join().unwrap(), ControlEvent::Finished);
        // A finish that happened before the wait also returns at once.
        assert_eq!(c.wait_for_pause_or_finish(), ControlEvent::Finished);
    }

    #[test]
    fn a_panicking_walk_still_finishes() {
        let c = Arc::new(ScanControl::new());
        let w = {
            let c = c.clone();
            std::thread::spawn(move || {
                let _g = c.finish_guard();
                panic!("walk")
            })
        };
        assert!(w.join().is_err());
        assert_eq!(c.wait_for_pause_or_finish(), ControlEvent::Finished);
    }

    #[test]
    fn atomic_bool_is_a_control_that_never_pauses() {
        let flag = AtomicBool::new(false);
        flag.on_inaccessible_root(&issue("/a"));
        flag.park_if_paused();
        assert!(!flag.is_stopped());
        flag.store(true, Ordering::Relaxed);
        assert!(flag.is_stopped());
    }
}
