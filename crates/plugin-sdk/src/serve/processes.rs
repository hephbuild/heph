//! The processes that the plugin starts. heph kills those that are left when it dies or closes the
//! connection, so it hears of each.
//!
//! The library has its own copy of `proc`, which knows nothing of heph's supervisor until it is told
//! where to send them.

use super::connection::{self, Connection};
use hproc::process_supervisor::{SupervisorSink, init_with_sink};
use plugin_abi::link;
use plugin_abi::protocol::pb;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The library's processes, by their numbers.
///
/// Locked while heph is told: it takes a process and its end in the order they are sent, so the two
/// are not mixed up here either.
static TOLD: Mutex<BTreeMap<i32, Told>> = Mutex::new(BTreeMap::new());

/// How heph was told of a process. It is told of the end in the same way.
struct Told {
    over: Vec<Arc<Connection>>,
    /// No call says which plugin of the library it is for, so it is for all of them: heph ends it
    /// with the last.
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
        // The newest first: heph kills a process that it hears of from an engine that has ended and
        // from no other, and the oldest is the likeliest to have.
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
        // An error only if none was told: heph has closed the others.
        ended.reduce(Result::or).unwrap_or(Ok(()))
    }

    fn register_fuse_root(&self, root: &Path) -> anyhow::Result<()> {
        anyhow::bail!(
            "a plugin cannot have heph unmount {}: the protocol has no op for that",
            root.display()
        )
    }
}

/// From now on heph hears of every process that the library starts.
pub(super) fn install() {
    // Else the tracker is heph's own, which each process reaches as one of heph's.
    if !link::one_copy() {
        init_with_sink(Box::new(ToHeph));
    }
}

/// Tells heph over `connection`, which is open, of the processes that are for all plugins of the
/// library and began before it: they are for this one too.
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

    /// Were it taken, a plugin's mount would stay behind when heph dies, and nobody would be told.
    #[test]
    fn a_mount_that_heph_cannot_undo_is_refused() {
        let refused = ToHeph.register_fuse_root(Path::new("/the/mount"));
        let why = refused.expect_err("heph would not unmount it").to_string();
        assert!(why.contains("unmount /the/mount"), "{why}");
    }
}
