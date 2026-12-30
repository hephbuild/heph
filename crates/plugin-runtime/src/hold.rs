//! How long the processes live that a plugin started and reported.

use crate::processes::TrackedGroups;
use hproc::process_supervisor::tracker;
use std::sync::{Arc, Mutex, PoisonError};

/// The processes of one plugin, as heph's end of its connection has them.
#[derive(Debug, Default)]
pub(crate) struct Processes {
    groups: TrackedGroups,
    /// Locked while a process is reported and while they end, so that each is either there to be
    /// killed or comes after that.
    ended: Mutex<bool>,
}

impl Processes {
    /// One that comes after the end is killed here: what started it was left behind, such as a
    /// runner's shutdown that was out of time, and there is no later end.
    pub(crate) fn track(&self, pid: i32) -> anyhow::Result<()> {
        let ended = self.ended.lock().unwrap_or_else(PoisonError::into_inner);
        self.groups.track(&tracker(), pid)?;
        if *ended {
            self.groups.kill_all(&tracker());
        }
        Ok(())
    }

    pub(crate) fn untrack(&self, pid: i32) -> anyhow::Result<()> {
        self.groups.untrack(&tracker(), pid)
    }

    /// Kills what is left of them.
    pub(crate) fn end(&self) {
        let mut ended = self.ended.lock().unwrap_or_else(PoisonError::into_inner);
        *ended = true;
        self.groups.kill_all(&tracker());
    }
}

/// Keeps the processes of a plugin alive: whoever loaded it has one, and each hook until it is closed.
/// The last one to go kills them, also when a call that never returns keeps the plugin itself.
#[derive(Debug, Clone, Default)]
pub struct ProcessHold {
    _last: Arc<Last>,
}

impl ProcessHold {
    pub(crate) fn on(processes: Arc<Processes>) -> Self {
        Self {
            _last: Arc::new(Last(processes)),
        }
    }
}

#[derive(Debug, Default)]
struct Last(Arc<Processes>);

impl Drop for Last {
    fn drop(&mut self) {
        self.0.end();
    }
}
