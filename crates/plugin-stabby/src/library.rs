//! What is kept once per loaded plugin library: the processes its code
//! started, and who still uses it.
//!
//! Two engines of one process that load one library run one copy of its code.
//! That copy keeps the first supervisor handle it is given, so what it starts
//! for the second engine is reported through the first one's. Which engine a
//! process belongs to is therefore unknown over this interface, and the
//! processes are the library's: they are killed when its last [`Hold`] goes.
//! The language server needs this: it opens its next engine before it drops
//! the one that runs.

use crate::abi::DynSupervisor;
use crate::host::HostSupervisor;
use hplugin_runtime::processes::TrackedGroups;
use hproc::process_supervisor;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Every library that was handed a supervisor, by an address in its image:
/// opening an image that is open already gives the same one. Never emptied,
/// as a library is never unloaded.
static LIBRARIES: Mutex<BTreeMap<usize, Arc<Library>>> = Mutex::new(BTreeMap::new());

/// One library's processes, and the number of [`Hold`]s on it.
#[derive(Debug, Default)]
pub(crate) struct Library {
    groups: TrackedGroups,
    /// Locked while a new process is reported and while the last hold goes, so
    /// that each process is either there for that hold to kill or comes after
    /// it.
    holds: Mutex<usize>,
}

impl Library {
    fn holds(&self) -> MutexGuard<'_, usize> {
        self.holds.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn track(&self, pgid: i32) -> anyhow::Result<()> {
        let tracker = process_supervisor::tracker();
        let holds = self.holds();
        self.groups.track(&tracker, pgid)?;
        // Started by code its engine had to leave behind, such as a runner's
        // shutdown that was out of time: there is no later end to kill it at.
        if *holds == 0 {
            self.groups.kill_all(&tracker);
        }
        Ok(())
    }

    pub(crate) fn untrack(&self, pgid: i32) -> anyhow::Result<()> {
        self.groups.untrack(&process_supervisor::tracker(), pgid)
    }
}

/// Keeps the processes a library started alive. The engine that loaded it has
/// one until it has ended, shared with the plugin's hooks, whose last events
/// are handled after that. Dropping a library's last one kills what it left
/// running.
#[derive(Debug)]
pub struct Hold(Arc<Library>);

impl Hold {
    /// A hold on the library whose image `address` is in.
    pub(crate) fn on(address: usize) -> Self {
        let library = Arc::clone(
            LIBRARIES
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(address)
                .or_default(),
        );
        *library.holds() += 1;
        Self(library)
    }

    /// The host's supervisor for the library's code to report to. Good for
    /// every hold on the library, not for this one alone.
    pub(crate) fn supervisor(&self) -> DynSupervisor {
        HostSupervisor::wrap(Arc::clone(&self.0))
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut holds = self.0.holds();
        *holds -= 1;
        if *holds == 0 {
            self.0.groups.kill_all(&process_supervisor::tracker());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::StableSupervisorDyn as _;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

    /// A supervisor that takes everything and does nothing.
    #[derive(Debug)]
    struct Taking;

    impl process_supervisor::SupervisorSink for Taking {
        fn track(&self, _: i32) -> anyhow::Result<()> {
            Ok(())
        }
        fn untrack(&self, _: i32) -> anyhow::Result<()> {
            Ok(())
        }
        fn register_fuse_root(&self, _: &std::path::Path) -> anyhow::Result<()> {
            Ok(())
        }
    }

    /// Holds on a library no other test has: `address` stands for its image.
    fn hold(address: usize) -> Hold {
        // Nothing for every test but a process's first.
        process_supervisor::init_with_sink(Box::new(Taking));
        Hold::on(address)
    }

    /// A `cat` a plugin started. Killed and reaped when dropped.
    struct Cat {
        child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
    }

    impl Cat {
        /// Started and reported through `supervisor`, as a plugin's copy of
        /// `proc` does.
        fn tracked(supervisor: &DynSupervisor) -> Self {
            let mut child = Command::new("/bin/cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .process_group(0)
                .spawn()
                .expect("start cat");
            let cat = Self {
                stdin: child.stdin.take().expect("stdin"),
                stdout: BufReader::new(child.stdout.take().expect("stdout")),
                child,
            };
            let pgid = i32::try_from(cat.child.id()).expect("pid");
            assert!(supervisor.track(pgid).is_empty());
            cat
        }

        /// Whether it lives: it answers, however late a signal lands.
        fn answers(&mut self) -> bool {
            let mut line = String::new();
            self.stdin.write_all(b"ping\n").is_ok()
                && self.stdout.read_line(&mut line).is_ok()
                && line == "ping\n"
        }

        /// Waits for its end, which only a signal brings: its input is open.
        fn assert_killed(&mut self) {
            let status = self.child.wait().expect("wait");
            assert_eq!(status.signal(), Some(9));
        }
    }

    impl Drop for Cat {
        fn drop(&mut self) {
            // Nothing once it was waited for.
            drop(self.child.kill());
            drop(self.child.wait());
        }
    }

    /// Two engines on one library, whose code keeps the first handle it was
    /// given: the first engine's end leaves every process alone, the last
    /// one's kills them all, whoever they were started for.
    #[test]
    fn a_librarys_processes_live_until_its_last_hold_goes() {
        let first = hold(1);
        let kept = first.supervisor();
        let mut for_first = Cat::tracked(&kept);
        let second = hold(1);
        drop(second.supervisor());
        let mut for_second = Cat::tracked(&kept);

        drop(first);
        assert!(for_first.answers() && for_second.answers());

        drop(second);
        for_first.assert_killed();
        for_second.assert_killed();
    }

    /// The code is still there after the last hold, and so is its handle: an
    /// engine that loads the library later has its processes ended too.
    #[test]
    fn a_library_loaded_again_has_its_processes_ended_again() {
        let first = hold(2);
        let kept = first.supervisor();
        drop(first);
        let again = hold(2);
        let mut cat = Cat::tracked(&kept);
        assert!(cat.answers());
        drop(again);
        cat.assert_killed();
    }

    #[test]
    fn one_librarys_end_is_not_anothers() {
        let (one, other) = (hold(3), hold(4));
        let mut cat = Cat::tracked(&other.supervisor());
        drop(one);
        assert!(cat.answers());
    }

    /// What code that outlived its engine still starts has no end to wait for.
    #[test]
    fn a_process_started_after_the_last_hold_is_killed_at_once() {
        let only = hold(5);
        let kept = only.supervisor();
        drop(only);
        Cat::tracked(&kept).assert_killed();
    }

    /// What the table rests on: a library that is opened again is the same
    /// image, also through another handle.
    #[test]
    fn opening_a_library_again_gives_the_same_address() {
        let path = if cfg!(target_os = "macos") {
            "/usr/lib/libSystem.B.dylib"
        } else {
            "libc.so.6"
        };
        let address = || {
            // SAFETY: the C library, which this process runs on already.
            let lib = unsafe { libloading::Library::new(path) }.expect("open");
            // SAFETY: only its address is taken.
            let symbol = unsafe { lib.get::<*const ()>(b"getpid\0") }.expect("symbol");
            let address = *symbol as usize;
            (lib, address)
        };
        assert_eq!(address().1, address().1);
    }
}
