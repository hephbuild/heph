//! What the fixtures of this directory start as a process. The tests run in the same process as the
//! plugin, so an option can name a file descriptor: the socket the started `cat` reads from and writes
//! to.

use anyhow::Context as _;
use hplugin::config::Options;
use hproc::process_supervisor;
use std::os::fd::{FromRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};

/// The socket whose descriptor the option `name` gives.
pub(crate) fn socket(options: &Options, name: &str) -> anyhow::Result<Option<UnixStream>> {
    let Some(fd) = options.get(name) else {
        return Ok(None);
    };
    let fd = fd.as_i64().context("a descriptor is a number")?;
    // SAFETY: the test gave up this descriptor of its own process for us.
    let fd = unsafe { OwnedFd::from_raw_fd(i32::try_from(fd)?) };
    Ok(Some(UnixStream::from(fd)))
}

/// Starts a `cat` and reports it, as the SDK's own spawning does. It ends with
/// the test's process at the latest, which closes the socket's other end.
pub(crate) fn start_cat(socket: UnixStream) -> anyhow::Result<()> {
    let output = OwnedFd::from(socket.try_clone()?);
    let mut child = Command::new("/bin/cat")
        .stdin(Stdio::from(OwnedFd::from(socket)))
        .stdout(Stdio::from(output))
        .process_group(0)
        .spawn()?;
    let pgid = i32::try_from(child.id())?;
    process_supervisor::tracker().track(pgid)?;
    std::thread::spawn(move || {
        drop(child.wait());
        drop(process_supervisor::tracker().untrack(pgid));
    });
    Ok(())
}
