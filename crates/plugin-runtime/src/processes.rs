//! The processes a loaded plugin started and reported, so that they end with
//! the plugin's engine instead of with heph.

use hproc::process_supervisor::{ChildId, ProcessTracker};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The process groups that every plugin tracks with heph's process supervisor,
/// each by the number of its leader.
///
/// All plugins share one map. heph can make several plugins of one library, and
/// a process that the library started outside of any call is reported for each
/// of them. The process then lives as long as the last of these plugins.
///
/// The lock is held while a report is forwarded, so that the supervisor gets the
/// reports about one number in the same order as this map.
static GROUPS: Mutex<BTreeMap<i32, Group>> = Mutex::new(BTreeMap::new());

#[derive(Debug)]
struct Group {
    /// As it was when the group was last reported.
    leader: Option<ChildId>,
    /// The [`TrackedGroups`] that track it. Never empty.
    holders: Vec<u64>,
}

/// The process groups that one plugin tracks.
///
/// Every report passes through here on its way to the supervisor's
/// [`ProcessTracker`]. The supervisor kills what is left when heph dies.
/// [`Self::kill_all`] kills what is left when the plugin's engine ends.
#[derive(Debug)]
pub struct TrackedGroups {
    holder: u64,
}

impl Default for TrackedGroups {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self {
            holder: NEXT.fetch_add(1, Ordering::Relaxed),
        }
    }
}

impl TrackedGroups {
    fn lock() -> MutexGuard<'static, BTreeMap<i32, Group>> {
        GROUPS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Track the group that `pgid` leads. If the supervisor refuses it, it is not
    /// remembered: the plugin gets the error, and does not report its end.
    pub fn track(&self, tracker: &ProcessTracker, pgid: i32) -> anyhow::Result<()> {
        let mut groups = Self::lock();
        let leader = ChildId::of(pgid);
        if let Some(group) = groups.get_mut(&pgid) {
            // The supervisor has the number already.
            group.leader = leader;
            if !group.holders.contains(&self.holder) {
                group.holders.push(self.holder);
            }
            return Ok(());
        }
        tracker.track(pgid)?;
        let holders = vec![self.holder];
        groups.insert(pgid, Group { leader, holders });
        Ok(())
    }

    /// Stop tracking the group that `pgid` leads, once no other plugin tracks it.
    /// This does nothing for a group that is not tracked. The plugin also reports
    /// the end of a group that [`Self::kill_all`] killed, and by then its number
    /// may belong to another process.
    pub fn untrack(&self, tracker: &ProcessTracker, pgid: i32) -> anyhow::Result<()> {
        let mut groups = Self::lock();
        let Some(group) = groups.get_mut(&pgid) else {
            return Ok(());
        };
        group.holders.retain(|holder| *holder != self.holder);
        if !group.holders.is_empty() {
            return Ok(());
        }
        groups.remove(&pgid);
        tracker.untrack(pgid)
    }

    /// Stop tracking this plugin's groups. Kill each one that no other plugin
    /// tracks and whose leader is still an unreaped child of heph
    /// ([`ChildId::kill`]).
    ///
    /// A group whose leader could not be identified when it was reported is not
    /// killed and stays tracked. The supervisor kills it when heph dies.
    pub fn kill_all(&self, tracker: &ProcessTracker) {
        Self::lock().retain(|&pgid, group| {
            if !group.holders.contains(&self.holder) {
                return true;
            }
            if group.holders.len() > 1 {
                group.holders.retain(|holder| *holder != self.holder);
                return true;
            }
            let Some(leader) = group.leader else {
                return true;
            };
            if leader.kill() {
                tracing::debug!(pgid, "killed a process that outlived its plugin's engine");
            }
            if let Err(e) = tracker.untrack(pgid) {
                tracing::debug!(pgid, error = %format!("{e:#}"), "untracking a killed process");
            }
            false
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hproc::process_supervisor::SupervisorSink;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
    use std::sync::Arc;

    /// A child that leads a group of its own, with a `cat` at its pipes. The
    /// `cat` is the child itself, or a process the child started. The child is
    /// killed and reaped when this is dropped, and a `cat` ends with its input.
    struct Cat {
        child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
    }

    impl Cat {
        fn start() -> Self {
            Self::from(&mut Command::new("/bin/cat"))
        }

        /// The `cat` as a grandchild of this process, and its pid.
        fn grandchild() -> (Self, i32) {
            let mut cat = Self::from(
                // `&` would give the `cat` /dev/null to read.
                Command::new("/bin/sh").args(["-c", "exec 3<&0; cat <&3 & echo $!; wait"]),
            );
            let mut pid = String::new();
            cat.stdout.read_line(&mut pid).expect("read its pid");
            (cat, pid.trim().parse().expect("a pid"))
        }

        fn from(command: &mut Command) -> Self {
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .process_group(0)
                .spawn()
                .expect("start a cat");
            Self {
                stdin: child.stdin.take().expect("stdin"),
                stdout: BufReader::new(child.stdout.take().expect("stdout")),
                child,
            }
        }

        fn pgid(&self) -> i32 {
            i32::try_from(self.child.id()).expect("pid")
        }

        /// Whether the `cat` is alive, asked by sending it a line to echo.
        fn answers(&mut self) -> bool {
            let mut line = String::new();
            self.stdin.write_all(b"ping\n").is_ok()
                && self.stdout.read_line(&mut line).is_ok()
                && line == "ping\n"
        }

        fn ended_by(&mut self) -> Option<i32> {
            self.child.wait().expect("wait").signal()
        }
    }

    impl Drop for Cat {
        fn drop(&mut self) {
            // Both do nothing if the child was already waited for.
            drop(self.child.kill());
            drop(self.child.wait());
        }
    }

    /// What reached the supervisor, which refuses everything if `down`.
    #[derive(Debug, Default)]
    struct Supervisor {
        seen: Mutex<Vec<(&'static str, i32)>>,
        down: bool,
    }

    #[derive(Debug)]
    struct Sink(Arc<Supervisor>);

    impl Supervisor {
        fn seen(&self) -> MutexGuard<'_, Vec<(&'static str, i32)>> {
            self.seen.lock().expect("lock")
        }
    }

    impl Sink {
        fn take(&self, what: &'static str, pgid: i32) -> anyhow::Result<()> {
            anyhow::ensure!(!self.0.down, "the supervisor is down");
            self.0.seen().push((what, pgid));
            Ok(())
        }
    }

    impl SupervisorSink for Sink {
        fn track(&self, pgid: i32) -> anyhow::Result<()> {
            self.take("track", pgid)
        }
        fn untrack(&self, pgid: i32) -> anyhow::Result<()> {
            self.take("untrack", pgid)
        }
        fn register_fuse_root(&self, _root: &std::path::Path) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn supervisor(down: bool) -> (Arc<Supervisor>, ProcessTracker) {
        let supervisor = Arc::new(Supervisor {
            down,
            ..Supervisor::default()
        });
        let tracker = ProcessTracker::from_sink(Box::new(Sink(Arc::clone(&supervisor))));
        (supervisor, tracker)
    }

    /// The end of the engine kills what is still tracked and nothing else. The
    /// plugin's late report about a killed group does not reach the supervisor.
    #[test]
    fn what_is_still_tracked_is_killed() {
        let (supervisor, tracker) = supervisor(false);
        let groups = TrackedGroups::default();
        let (mut left, mut done) = (Cat::start(), Cat::start());
        for cat in [&left, &done] {
            groups.track(&tracker, cat.pgid()).expect("track");
        }
        groups.untrack(&tracker, done.pgid()).expect("untrack");

        groups.kill_all(&tracker);

        assert_eq!(left.ended_by(), Some(libc::SIGKILL));
        assert!(done.answers(), "it was no longer tracked");
        groups.untrack(&tracker, left.pgid()).expect("untrack");
        assert_eq!(
            *supervisor.seen(),
            [
                ("track", left.pgid()),
                ("track", done.pgid()),
                ("untrack", done.pgid()),
                ("untrack", left.pgid()),
            ]
        );
    }

    /// When two plugins track one group, the last one to end kills it, whichever
    /// that is, and the supervisor is told of the group once. Neither the end of
    /// the other plugin nor its report changes the group.
    #[test]
    fn a_group_of_two_plugins_ends_with_the_last() {
        for ends_by_report in [false, true] {
            let (supervisor, tracker) = supervisor(false);
            let (first, last) = (TrackedGroups::default(), TrackedGroups::default());
            let mut cat = Cat::start();
            for groups in [&first, &last, &last] {
                groups.track(&tracker, cat.pgid()).expect("track");
            }
            match ends_by_report {
                true => first.untrack(&tracker, cat.pgid()).expect("untrack"),
                false => first.kill_all(&tracker),
            }
            // It tracks no group any more, so this changes nothing.
            first.kill_all(&tracker);
            assert!(cat.answers(), "the last one has it");
            assert_eq!(*supervisor.seen(), [("track", cat.pgid())]);

            last.kill_all(&tracker);
            assert_eq!(cat.ended_by(), Some(libc::SIGKILL));
            let seen = [("track", cat.pgid()), ("untrack", cat.pgid())];
            assert_eq!(*supervisor.seen(), seen);
        }
    }

    /// A process that is not a child of heph is never signalled, whatever the
    /// plugin reported. The tests of `ChildId` cover a process that got the
    /// number of a tracked child.
    #[test]
    fn somebody_elses_process_is_not_signalled() {
        let (_supervisor, tracker) = supervisor(false);
        let groups = TrackedGroups::default();
        let (mut cat, pid) = Cat::grandchild();
        groups.track(&tracker, pid).expect("track");
        groups.kill_all(&tracker);
        assert!(cat.answers());
    }

    /// When the supervisor refuses a report, the plugin gets the error and must
    /// handle the process itself. heph does not kill it.
    #[test]
    fn a_group_the_supervisor_did_not_take_is_not_tracked() {
        let (_supervisor, tracker) = supervisor(true);
        let groups = TrackedGroups::default();
        let mut cat = Cat::start();
        groups
            .track(&tracker, cat.pgid())
            .expect_err("the supervisor is down");
        groups.kill_all(&tracker);
        assert!(cat.answers());
    }

    /// Only the supervisor may kill a group whose leader could not be
    /// identified, and the plugin's report of its end is still forwarded.
    #[test]
    fn an_unidentified_group_is_left_to_the_supervisor() {
        let (supervisor, tracker) = supervisor(false);
        let groups = TrackedGroups::default();
        // No process has this number.
        groups.track(&tracker, i32::MAX).expect("track");
        groups.kill_all(&tracker);
        groups.untrack(&tracker, i32::MAX).expect("untrack");
        assert_eq!(
            *supervisor.seen(),
            [("track", i32::MAX), ("untrack", i32::MAX)]
        );
    }
}
