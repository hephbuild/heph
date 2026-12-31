//! Two files beside the socket of a session's agent, in which heph and the agent
//! tell each other about CAs.
//!
//! The command that opens a session gets the bundle, so that its own downloads
//! work. The session's targets must not inherit the bundle, because they would
//! get it even where they declare something else. So heph writes down the values
//! that the bundle replaced, and the agent puts them back. The agent then answers
//! with the variables of its environment that can name a CA file.
//!
//! Only the user can read the files, and each is deleted once it is read. A file
//! is a list of `NAME=VALUE`, or `NAME` for a variable that was not set. A NUL
//! ends each entry, because no name or value can hold one.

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
    /// The value that heph gives each variable in `was`. If heph has no bundle,
    /// this is heph's home and `was` is empty.
    pub(crate) bundle: PathBuf,
    /// The variables that name the bundle, with the values that it replaced.
    pub(crate) was: Vec<Entry>,
}

/// The two files beside a socket. A drop deletes those that are still there.
pub(crate) struct Files {
    /// heph writes [`BUNDLE`] here, then [`Handoff::was`].
    handoff: PathBuf,
    /// The agent writes its variables here.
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

    /// Write `handoff` for the agent, which reads it in [`take_over`]. This
    /// replaces the files that a killed heph left.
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
        // Usually the files are not there, so an error is normal.
        _ = std::fs::remove_file(&self.handoff);
        _ = std::fs::remove_file(&self.answer);
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        self.delete();
    }
}

/// The answer that the agent still has to write, once its environment is the one
/// that targets get.
#[derive(Debug)]
pub(crate) struct Answer(PathBuf);

impl Answer {
    pub(crate) fn write(self) -> anyhow::Result<()> {
        // heph finds out which of these name CAs.
        let mine: Vec<Entry> = std::env::vars_os()
            .filter(|(_, v)| Path::new(v).is_absolute())
            .map(|(k, v)| (k, Some(v)))
            .collect();
        write(&self.0, &mine)
    }
}

/// Put back the variables that heph replaced. The agent calls this before it
/// opens `socket`, and then writes the answer. Without a file from heph this
/// does nothing.
///
/// # Safety
///
/// No other thread may exist: this changes the process's environment.
pub(crate) unsafe fn take_over(socket: &Path) -> anyhow::Result<Option<Answer>> {
    // A drop would delete the answer. heph deletes it, once it has read it.
    let files = std::mem::ManuallyDrop::new(Files::beside(socket));
    if !files.handoff.exists() {
        return Ok(None);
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
            // SAFETY: the caller guarantees that no other thread exists.
            Some(was) => unsafe { std::env::set_var(&name, was) },
            // SAFETY: as above.
            None => unsafe { std::env::remove_var(&name) },
        }
    }
    // If the agent cannot see the bundle at its path, neither can a target. The
    // same is true for heph's home and a later bundle. A missing answer tells
    // heph this.
    Ok(Path::new(&bundle)
        .exists()
        .then(|| Answer(files.answer.clone())))
}

/// Whether a variable still has the value that heph gave it. If not, the launch
/// changed or removed it, and the agent leaves it as it is.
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
        // A killed heph left this file.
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
    fn the_agent_answers_without_a_bundle_if_it_sees_hephs_home() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("x.sock");
        let files = Files::beside(&socket);
        for (home, answers) in [
            (dir.path().to_path_buf(), true),
            (dir.path().join("elsewhere"), false),
        ] {
            let handoff = Handoff {
                bundle: home,
                was: Vec::new(),
            };
            files.hand_over(&handoff).expect("hand over");
            // SAFETY: the handoff has no variable, so the environment stays as it is.
            if let Some(answer) = unsafe { take_over(&socket) }.expect("take over") {
                answer.write().expect("answer");
            }
            assert_eq!(files.answer().is_ok(), answers);
        }
    }

    #[test]
    fn only_what_heph_gave_is_put_back() {
        let bundle = OsStr::new("/home/machine/x.pem");
        assert!(still_given(Some(bundle), bundle));
        assert!(!still_given(Some(OsStr::new("/shells.pem")), bundle));
        assert!(!still_given(None, bundle));
    }
}
