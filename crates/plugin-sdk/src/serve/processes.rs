//! Tells heph about each process that the plugin starts. heph kills the processes that are left when it
//! dies or closes the connection.
//!
//! The library has its own copy of `proc`, which does not know heph's supervisor. [`install`] tells
//! that copy where to report the processes.

use super::connection::{self, Connection};
use hproc::process_supervisor::{SupervisorSink, init_with_sink};
use plugin_abi::link;
use plugin_abi::protocol::pb;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The library's processes, by pid.
///
/// This stays locked while heph is told. heph handles the start and the end of a process in the order
/// in which they are sent, so they must be sent in the right order.
static TOLD: Mutex<BTreeMap<i32, Told>> = Mutex::new(BTreeMap::new());

/// The connections over which heph was told of a process. heph is told of its end over the same ones.
struct Told {
    over: Vec<Arc<Connection>>,
    /// The process was not started in a call, so it is not known which plugin of the library it is
    /// for. It counts as a process of all of them, and heph kills it when the last one ends.
    for_all: bool,
}

fn told() -> MutexGuard<'static, BTreeMap<i32, Told>> {
    TOLD.lock().unwrap_or_else(PoisonError::into_inner)
}

fn track(pid: i32, over: &Connection) -> anyhow::Result<()> {
    over.heph.track_process(pb::TrackProcessRequest {
        pid: Some(pid),
        ..Default::default()
    })
}

#[derive(Debug)]
struct ToHeph;

impl SupervisorSink for ToHeph {
    fn track(&self, pid: i32) -> anyhow::Result<()> {
        let mut told = told();
        let called_by = connection::called_by();
        let for_all = called_by.is_none();
        let mut over = called_by.map_or_else(connection::open, |one| vec![one]);
        // Tell the newest connection first. heph kills a process that it knows only from an engine that
        // has ended, and the engine of the oldest connection is the most likely to have ended.
        over.reverse();
        let mut why = None;
        over.retain(|over| track(pid, over).map_err(|e| why = Some(e)).is_ok());
        if over.is_empty() {
            let closed = || anyhow::anyhow!("heph has closed the connection");
            return Err(why.unwrap_or_else(closed));
        }
        told.insert(pid, Told { over, for_all });
        Ok(())
    }

    fn untrack(&self, pid: i32) -> anyhow::Result<()> {
        let mut told = told();
        let Some(Told { over, .. }) = told.remove(&pid) else {
            return Ok(());
        };
        let ended = over.iter().map(|over| {
            over.heph.untrack_process(pb::UntrackProcessRequest {
                pid: Some(pid),
                ..Default::default()
            })
        });
        // Fail only if no connection worked: heph has closed the ones that did not.
        ended.reduce(Result::or).unwrap_or(Ok(()))
    }

    fn register_fuse_root(&self, root: &Path) -> anyhow::Result<()> {
        anyhow::bail!(
            "a plugin cannot have heph unmount {}: the protocol has no op for that",
            root.display()
        )
    }
}

/// Makes the library report every process that it starts to heph.
pub(super) fn install() {
    // With one copy, `proc` already reports to heph's own supervisor.
    if !link::one_copy() {
        init_with_sink(Box::new(ToHeph));
    }
}

/// Tells heph over `connection`, which must be open, about the older processes that count as processes
/// of all plugins of the library. They count as processes of this plugin too.
pub(super) fn share(connection: &Arc<Connection>) {
    for (pid, told) in told().iter_mut().filter(|(_, told)| told.for_all) {
        let knows = told.over.iter().any(|over| Arc::ptr_eq(over, connection));
        if !knows && track(*pid, connection).is_ok() {
            told.over.push(connection.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// If the mount were accepted, it would stay behind when heph dies, and nothing would report it.
    #[test]
    fn a_mount_that_heph_cannot_undo_is_refused() {
        let refused = ToHeph.register_fuse_root(Path::new("/the/mount"));
        let why = refused.expect_err("heph would not unmount it").to_string();
        assert!(why.contains("unmount /the/mount"), "{why}");
    }
}
