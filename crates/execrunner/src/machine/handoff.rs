//! What heph and a session's agent tell each other of CAs, in two files beside
//! the agent's socket.
//!
//! The command that opens a session gets the bundle, so that its own downloads
//! work. The session's targets must not inherit that: they would get it even
//! where they declare something else. So heph writes down what the bundle
//! replaced, the agent puts it back, and answers with the variables of its
//! environment that can name a CA file.
//!
//! Both files are only the user's to read, and gone once read. Each is a list
//! of `NAME=VALUE`, or `NAME` for a variable that was not set, with a NUL after
//! each: neither can hold one.

use anyhow::Context as _;
use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

/// A variable's name, and its value if it has one.
type Entry = (OsString, Option<OsString>);

/// What the command that opens a session gets.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Handoff {
    /// The value that heph gives each variable of `was`.
    pub(crate) bundle: PathBuf,
    /// Those variables, as they are without heph.
    pub(crate) was: Vec<Entry>,
}

/// The files beside a socket. Deleted when dropped, if nobody did yet.
pub(crate) struct Files {
    /// From heph: [`BUNDLE`], then [`Handoff::was`].
    handoff: PathBuf,
    /// From the agent: its variables.
    answer: PathBuf,
}

/// The name of the first entry, whose value is the bundle's path.
const BUNDLE: &str = "bundle";

impl Files {
    pub(crate) fn beside(socket: &Path) -> Self {
        Self {
            handoff: socket.with_extension("env"),
            answer: socket.with_extension("cas"),
        }
    }

    /// For the agent to [`take_over`]. Replaces what a killed heph left.
    pub(crate) fn hand_over(&self, handoff: &Handoff) -> anyhow::Result<()> {
        self.delete();
        let bundle = (BUNDLE.into(), Some(handoff.bundle.clone().into()));
        write(&self.handoff, std::iter::once(&bundle).chain(&handoff.was))
    }

    /// What the agent answered.
    pub(crate) fn answer(&self) -> anyhow::Result<Vec<(OsString, OsString)>> {
        let entries = read(&self.answer)?.into_iter();
        Ok(entries.filter_map(|(k, v)| Some((k, v?))).collect())
    }

    fn delete(&self) {
        // Not there is the usual case.
        _ = std::fs::remove_file(&self.handoff);
        _ = std::fs::remove_file(&self.answer);
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        self.delete();
    }
}

/// The agent's part, before it opens `socket`. Without a file from heph there is
/// nothing to do.
///
/// # Safety
///
/// No other thread may exist: this changes the process's environment.
pub(crate) unsafe fn take_over(socket: &Path) -> anyhow::Result<()> {
    // Not dropped: heph deletes the answer, once it has read it.
    let files = std::mem::ManuallyDrop::new(Files::beside(socket));
    if !files.handoff.exists() {
        return Ok(());
    }
    let mut entries = read(&files.handoff)?.into_iter();
    _ = std::fs::remove_file(&files.handoff);
    let bundle = entries.next().and_then(|(_, path)| path);
    let bundle = bundle.context("heph's file names no bundle")?;
    for (name, was) in entries {
        if !still_given(std::env::var_os(&name).as_deref(), &bundle) {
            continue;
        }
        match was {
            // SAFETY: the caller's promise, that this is the only thread.
            Some(was) => unsafe { std::env::set_var(&name, was) },
            // SAFETY: as above.
            None => unsafe { std::env::remove_var(&name) },
        }
    }
    // Where this machine's files are not at the same place, the bundle is of no
    // use to a target. No answer says so.
    if !Path::new(&bundle).is_file() {
        return Ok(());
    }
    // heph says which of them name CAs.
    let mine: Vec<Entry> = std::env::vars_os()
        .filter(|(_, v)| Path::new(v).is_absolute())
        .map(|(k, v)| (k, Some(v)))
        .collect();
    write(&files.answer, &mine)
}

/// Whether a variable is as heph gave it. Any other value, or none, is the
/// shell's own word, and stays.
fn still_given(now: Option<&OsStr>, bundle: &OsStr) -> bool {
    now == Some(bundle)
}

fn write<'a>(path: &Path, entries: impl IntoIterator<Item = &'a Entry>) -> anyhow::Result<()> {
    let mut bytes = Vec::new();
    for (name, value) in entries {
        bytes.extend_from_slice(name.as_bytes());
        if let Some(value) = value {
            bytes.push(b'=');
            bytes.extend_from_slice(value.as_bytes());
        }
        bytes.push(0);
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(&bytes))
        .with_context(|| format!("write {path:?}"))
}

fn read(path: &Path) -> anyhow::Result<Vec<Entry>> {
    let bytes = std::fs::read(path).with_context(|| format!("read {path:?}"))?;
    let os = |b: &[u8]| OsString::from_vec(b.to_vec());
    Ok(bytes
        .split_inclusive(|b| *b == 0)
        .filter_map(|entry| entry.strip_suffix(&[0]))
        .map(|entry| {
            let mut parts = entry.splitn(2, |b| *b == b'=');
            let name = parts.next().map(os).unwrap_or_default();
            (name, parts.next().map(os))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn a_handoff_is_private_and_exact_and_goes_away() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = Files::beside(&dir.path().join("x.sock"));
        let raw = OsString::from_vec(vec![b'/', 0xff, b'=', b'\n']);
        let was: Vec<Entry> = vec![
            ("A".into(), Some(raw)),
            ("B".into(), None),
            ("C".into(), Some("".into())),
        ];
        let handoff = Handoff {
            bundle: "/a=b/machine/x.pem".into(),
            was: was.clone(),
        };
        // What a killed heph left is replaced.
        std::fs::write(&files.handoff, "old").expect("write");
        files.hand_over(&handoff).expect("hand over");
        let mode = std::fs::metadata(&files.handoff)
            .expect("stat")
            .permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);
        let mut got = read(&files.handoff).expect("read").into_iter();
        let bundle = (BUNDLE.into(), Some("/a=b/machine/x.pem".into()));
        assert_eq!(got.next(), Some(bundle));
        assert_eq!(got.collect::<Vec<_>>(), was);
        drop(files);
        assert_eq!(std::fs::read_dir(dir.path()).expect("list").count(), 0);
    }

    #[test]
    fn only_what_heph_gave_is_put_back() {
        let bundle = OsStr::new("/home/machine/x.pem");
        assert!(still_given(Some(bundle), bundle));
        assert!(!still_given(Some(OsStr::new("/shells.pem")), bundle));
        assert!(!still_given(None, bundle));
    }
}
