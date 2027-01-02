//! Whether a container runs for this machine, and which CA certificates its image
//! has. The `oci` runner answers [`ExecRunner::network`] with this.
//!
//! # Whether the container runs for this machine
//!
//! The name that the daemon gives itself does not tell: OrbStack and Docker
//! Desktop run the daemon in a VM with a name of its own, and its containers still
//! reach the network through this machine. Two checks together tell:
//!
//! - The docker client reaches the daemon over a unix socket.
//! - The container reads a file that this process just wrote, with content that
//!   nobody can guess. A unix socket can lead to another machine, for example
//!   through `ssh -L`, but that machine does not have the file.
//!
//! Both are also true for a daemon on another machine if its socket is forwarded to
//! this one and heph's home is on a network folder that both machines mount at the
//! same path. heph takes such a container for one on this machine.
//!
//! This does not tell whether `127.0.0.1` in the container is this machine. The
//! question of a route to heph has its own rule
//! ([`route_for`](super::exec_runner)).
//!
//! [`ExecRunner::network`]: hexecrunner::registry::ExecRunner::network

use super::docker_cli::{Limits, StdoutTooLong, docker_output_limited};
use anyhow::Context as _;
use hcore::hasync::Cancellable;
use hexecrunner::machine::bundle;
use hexecrunner::machine::certs::{self, CertSet};
use hexecrunner::machine::table::{MAIN_CA_VAR, SYSTEM_BUNDLES};
use std::ffi::{OsStr, OsString};
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Output;
use std::time::{Duration, Instant};

/// The docker calls that share one deadline.
pub(super) struct Calls<'a> {
    pub(super) docker: &'a str,
    pub(super) ctoken: &'a (dyn Cancellable + Send + Sync),
    pub(super) deadline: Instant,
}

/// What a check found out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Found {
    ThisMachine,
    OtherMachine,
    /// Why this is not known, as a part of a sentence.
    Unknown(String),
}

/// What a container has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Seen {
    /// The file that this process wrote, and these CA files.
    ThisMachine(CaFiles),
    /// Why it did not read the file, as a part of a sentence. This does not say which
    /// machine it runs for: a VM on this machine may not share heph's home.
    Unknown(String),
}

/// The CA files of a container.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct CaFiles {
    /// Those of [`SYSTEM_BUNDLES`] that exist, in that order.
    system: Vec<OsString>,
    /// What the container's own [`MAIN_CA_VAR`] names.
    named: Option<Named>,
}

/// The value of [`MAIN_CA_VAR`] in a container.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Named {
    path: OsString,
    exists: bool,
}

/// A value of [`MAIN_CA_VAR`] in a container that names no file with CAs.
#[derive(Debug)]
pub(super) struct Skipped {
    pub(super) path: OsString,
    pub(super) why: anyhow::Error,
}

/// A docker call that fails or is late is an error here and never an answer. heph
/// keeps an answer for all targets of the runner, and asks again after an error.
impl Calls<'_> {
    /// `docker <args>` with at most `stdout` bytes of output. `what` names the call
    /// in an error.
    async fn output<S: AsRef<OsStr>>(
        &self,
        what: &str,
        args: impl IntoIterator<Item = S>,
        stdout: u64,
    ) -> anyhow::Result<Output> {
        let limits = Limits {
            deadline: Some(self.deadline.saturating_duration_since(Instant::now())),
            stdout: Some(stdout),
        };
        docker_output_limited(self.docker, args, self.ctoken, limits)
            .await
            .with_context(|| format!("run `docker {what}`"))
    }

    /// Whether the docker client reaches its daemon over a unix socket.
    /// `docker_host` is the `DOCKER_HOST` of the client. The client uses its
    /// context only without one.
    pub(super) async fn endpoint(&self, docker_host: Option<&OsStr>) -> anyhow::Result<Found> {
        if let Some(host) = docker_host.filter(|host| !host.is_empty()) {
            return Ok(of_endpoint(&host.to_string_lossy()));
        }
        let args = [
            "context",
            "inspect",
            "--format",
            "{{.Endpoints.docker.Host}}",
        ];
        let out = self.output("context inspect", args, MAX_ANSWER).await?;
        ensure_success("context inspect", &out)?;
        let host = String::from_utf8_lossy(&out.stdout);
        let host = host.trim();
        if host.is_empty() {
            return Ok(Found::Unknown(
                "the docker context names no endpoint".to_string(),
            ));
        }
        Ok(of_endpoint(host))
    }

    /// Whether the container `id` reads a new file in `dir`, which it has at the
    /// same path, and which CA files it has. The file is gone when this returns or
    /// is dropped.
    ///
    /// The user of the container reads it, as a target does. That user also has to
    /// read heph's CA bundle, which is as readable as this file.
    pub(super) async fn look_inside(&self, id: &str, dir: &Path) -> anyhow::Result<Seen> {
        let mut secret = [0_u8; 16];
        getrandom::fill(&mut secret).map_err(|e| anyhow::anyhow!("get random bytes: {e}"))?;
        let secret = hex::encode(secret);
        // Its drop deletes it, also after a cancel.
        let file = new_file(dir, &secret)
            .with_context(|| format!("write a file in {dir:?} for the container to read"))?;

        let script: [&OsStr; 6] = [
            "exec".as_ref(),
            id.as_ref(),
            "sh".as_ref(),
            "-c".as_ref(),
            LOOK_INSIDE.as_ref(),
            "sh".as_ref(),
        ];
        let bundles = SYSTEM_BUNDLES.map(|path| format!("/{path}"));
        let args = script
            .into_iter()
            .chain([file.path().as_os_str()])
            .chain(bundles.iter().map(OsStr::new))
            .chain([OsStr::new(MAIN_CA_VAR)]);
        let out = self.output("exec", args, MAX_ANSWER).await?;
        let dir = dir.display();
        let unseen = || format!("the container does not see the file that heph wrote in {dir}");
        Ok(match out.status.code() {
            Some(0) => match files_after(&secret, &out.stdout) {
                Some(files) => Seen::ThisMachine(files),
                // Another file is at the same path.
                None => Seen::Unknown(unseen()),
            },
            Some(NO_SUCH_FILE) => Seen::Unknown(unseen()),
            Some(UNREADABLE) => Seen::Unknown(format!(
                "the user of the container cannot read the files in {dir}"
            )),
            Some(UNSEARCHABLE) => Seen::Unknown(format!(
                "the user of the container cannot search {dir} or a folder above it"
            )),
            _ => return Err(refused("exec", &out)),
        })
    }

    /// The CAs in the `files` of the container `id`, as PEM: those of its first system
    /// bundle that is a list of certificates, and those of the file that its
    /// [`MAIN_CA_VAR`] names. Also returns the latter if it gave no CAs.
    ///
    /// It is an error if heph cannot read a file that exists. `docker cp` reads a file
    /// from outside. So the image needs no program for it, and the user of the container
    /// does not have to be able to read it. If that fails for the file that the variable
    /// names, heph reads the file with `cat` in the container.
    pub(super) async fn cas_of(
        &self,
        id: &str,
        files: &CaFiles,
    ) -> anyhow::Result<(Vec<u8>, Option<Skipped>)> {
        let mut cas = CertSet::default();
        for path in &files.system {
            match self.copy(id, path).await? {
                Ok(found) => {
                    cas = found;
                    break;
                }
                Err(why) => tracing::debug!(
                    container = id,
                    ?path,
                    why = %format!("{why:#}"),
                    "ignored a file of the image that is no CA bundle"
                ),
            }
        }
        let Some(Named { path, exists }) = &files.named else {
            return Ok((bundle::pem_of(&cas).into_bytes(), None));
        };
        let found = if !Path::new(path).is_absolute() {
            Err(anyhow::anyhow!("its path is relative"))
        } else if !exists {
            Err(anyhow::anyhow!(
                "the user of the container finds no file there"
            ))
        } else {
            match self.copy(id, path).await {
                Ok(found) => found,
                Err(e) => self.cat(id, path).await.ok_or(e)?,
            }
        };
        let with_it = found.and_then(|found| {
            let pem = bundle::pem_of(&cas.union(&found));
            // heph refuses a larger answer, and the targets then get no CAs.
            anyhow::ensure!(
                pem.len() as u64 <= certs::MAX_SOURCE_BYTES,
                "the CAs of the container are too large with it"
            );
            Ok(pem)
        });
        Ok(match with_it {
            Ok(pem) => (pem.into_bytes(), None),
            Err(why) => {
                let path = path.clone();
                let skipped = Some(Skipped { path, why });
                (bundle::pem_of(&cas).into_bytes(), skipped)
            }
        })
    }

    /// The certificates in the file at `path` in the container `id`. The inner error
    /// is why it is no list of certificates.
    async fn copy(&self, id: &str, path: &OsStr) -> anyhow::Result<anyhow::Result<CertSet>> {
        let mut from = OsString::from(id);
        from.push(":");
        from.push(path);
        // `-L`: on many distributions the path of the bundle is a link.
        let args: [&OsStr; 4] = ["cp".as_ref(), "-L".as_ref(), &from, "-".as_ref()];
        let out = match self.output("cp", args, MAX_TAR).await {
            Ok(out) => out,
            // A second try would find the same large file.
            Err(e) if e.is::<StdoutTooLong>() => return Ok(Err(e)),
            Err(e) => return Err(e),
        };
        ensure_success("cp", &out)
            .with_context(|| format!("copy {path:?} out of the container"))?;
        Ok(bundle_in(&out.stdout))
    }

    /// [`copy`](Self::copy) for a file that `docker cp` does not see, such as one on a
    /// `tmpfs`. `None` if this cannot read it either.
    async fn cat(&self, id: &str, path: &OsStr) -> Option<anyhow::Result<CertSet>> {
        let args: [&OsStr; 5] = [
            "exec".as_ref(),
            id.as_ref(),
            "cat".as_ref(),
            "--".as_ref(),
            path,
        ];
        let out = match self.output("exec", args, certs::MAX_SOURCE_BYTES).await {
            Ok(out) => out,
            Err(e) if e.is::<StdoutTooLong>() => return Some(Err(e)),
            Err(_) => return None,
        };
        out.status
            .success()
            .then(|| Ok(certs::parse(&out.stdout)?.into_iter().collect()))
    }
}

/// Prints the first line of the file `$1`. Each other argument is an absolute path or
/// the name of a variable. For each of them that is set or exists, this prints one
/// record with a NUL after it:
///
/// - `=<path>` for a path that is a file.
/// - `<name>=<path>` for a variable that names a file.
/// - `!<name>=<path>` for a variable that names none.
///
/// `docker exec` gives the script the `ENV` of the image and the `-e` of
/// `docker run`, and no variable of this machine.
///
/// An image that can hold a container open has `sh`, but it may have no `cat`.
const LOOK_INSIDE: &str = r#"if [ ! -e "$1" ]; then
  dir=${1%/*}
  while [ -n "$dir" ] && [ ! -e "$dir" ]; do dir=${dir%/*}; done
  [ -x "${dir:-/}" ] || exit 46
  exit 44
fi
read -r line < "$1" || exit 45
printf '%s\n' "$line"
shift
for item; do
  case "$item" in
  /*) name= file=$item ;;
  *) name=$item; eval "file=\${$item-}" ;;
  esac
  if [ -z "$file" ]; then continue; fi
  if [ -f "$file" ]; then printf '%s=%s\0' "$name" "$file"
  elif [ -n "$name" ]; then printf '!%s=%s\0' "$name" "$file"
  fi
done"#;

/// The files that [`LOOK_INSIDE`] printed in `out`, or `None` if it did not read the
/// line `secret`.
fn files_after(secret: &str, out: &[u8]) -> Option<CaFiles> {
    let records = out.strip_prefix(secret.as_bytes())?.strip_prefix(b"\n")?;
    let mut files = CaFiles::default();
    for record in records.split(|b| *b == 0) {
        let (exists, record) = match record.strip_prefix(b"!") {
            Some(record) => (false, record),
            None => (true, record),
        };
        // Only the first `=`: a path can have one too.
        let mut parts = record.splitn(2, |b| *b == b'=');
        let (Some(name), Some(path)) = (parts.next(), parts.next()) else {
            continue;
        };
        let path = OsStr::from_bytes(path).to_owned();
        if name.is_empty() {
            files.system.push(path);
        } else {
            files.named = Some(Named { path, exists });
        }
    }
    Some(files)
}

/// The exit codes of [`LOOK_INSIDE`]. `docker exec` itself uses 1 and 125 to 127.
const NO_SUCH_FILE: i32 = 44;
const UNREADABLE: i32 = 45;
/// A folder on the way to the file is there, but the user may not search it. Nothing
/// below it exists for that user, so [`NO_SUCH_FILE`] would give the wrong reason.
const UNSEARCHABLE: i32 = 46;

/// More than any answer to a question here.
const MAX_ANSWER: u64 = 64 * 1024;

/// The largest CA file that heph reads, with room for what `tar` adds.
const MAX_TAR: u64 = certs::MAX_SOURCE_BYTES + 64 * 1024;

fn of_endpoint(host: &str) -> Found {
    if host.starts_with("unix://") {
        Found::ThisMachine
    } else {
        Found::OtherMachine
    }
}

fn ensure_success(what: &str, out: &Output) -> anyhow::Result<()> {
    if out.status.success() {
        return Ok(());
    }
    Err(refused(what, out))
}

/// Why `docker <what>` ended without an answer.
fn refused(what: &str, out: &Output) -> anyhow::Error {
    let said = String::from_utf8_lossy(&out.stderr);
    anyhow::anyhow!("`docker {what}` failed ({}): {}", out.status, said.trim())
}

/// A file in `dir` that holds the line `text` and that every user may read.
fn new_file(dir: &Path, text: &str) -> std::io::Result<tempfile::NamedTempFile> {
    let mut file = tempfile::Builder::new()
        .prefix("container-check-")
        .tempfile_in(dir)?;
    writeln!(file, "{text}")?;
    let readable = std::fs::Permissions::from_mode(0o644);
    file.as_file().set_permissions(readable)?;
    Ok(file)
}

/// The one file in `archive`, which `docker cp` wrote. Fails if it is no list of
/// certificates.
fn bundle_in(archive: &[u8]) -> anyhow::Result<CertSet> {
    let mut archive = tar::Archive::new(archive);
    let mut entries = archive.entries().context("read what `docker cp` wrote")?;
    let entry = entries.next().context("`docker cp` wrote no file")?;
    let entry = entry.context("read what `docker cp` wrote")?;
    anyhow::ensure!(
        entry.header().entry_type().is_file(),
        "it is no regular file"
    );
    let mut bytes = Vec::new();
    entry
        .take(certs::MAX_SOURCE_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("read the file that `docker cp` wrote")?;
    anyhow::ensure!(
        bytes.len() as u64 <= certs::MAX_SOURCE_BYTES,
        "it is larger than a CA file may be"
    );
    Ok(certs::parse(&bytes)?.into_iter().collect())
}

/// How long all docker calls for one answer may take together, without the start of
/// the container. heph waits 5 seconds for the answer.
pub(super) const NETWORK_LIMIT: Duration = Duration::from_millis(4_500);

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a unix socket can lead to a daemon on this machine without a network in
    /// between.
    #[test]
    fn only_a_unix_socket_can_be_this_machine() {
        let cases = [
            ("unix:///var/run/docker.sock", Found::ThisMachine),
            ("tcp://127.0.0.1:2375", Found::OtherMachine),
            ("ssh://me@far", Found::OtherMachine),
            ("npipe:////./pipe/docker_engine", Found::OtherMachine),
            ("127.0.0.1:2375", Found::OtherMachine),
        ];
        for (host, found) in cases {
            assert_eq!(of_endpoint(host), found, "{host}");
        }
    }

    /// An archive with one entry, as `docker cp` writes it.
    fn archive(kind: tar::EntryType, content: &[u8]) -> Vec<u8> {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        let mut builder = tar::Builder::new(Vec::new());
        builder
            .append_data(&mut header, "bundle", content)
            .expect("append");
        builder.into_inner().expect("finish")
    }

    /// heph refuses an answer that is no list of certificates, and the targets then
    /// get no CAs at all. So such a file must not reach the answer.
    #[test]
    fn a_file_that_is_no_ca_bundle_is_refused() {
        let file = tar::EntryType::Regular;
        let large = vec![b'\n'; usize::try_from(certs::MAX_SOURCE_BYTES).expect("fits") + 1];
        let cases = [
            (Vec::new(), "no file"),
            (b"this is no archive".to_vec(), "read what `docker cp`"),
            (archive(tar::EntryType::Directory, b""), "no regular file"),
            (archive(file, b""), "no certificate"),
            (archive(file, b"PATH=/x"), "no certificate"),
            (archive(file, &large), "larger"),
        ];
        for (hostile, says) in cases {
            let e = bundle_in(&hostile).expect_err(says);
            assert!(format!("{e:#}").contains(says), "{says}: {e:#}");
        }
    }

    /// Without the file's mode, a container that runs as another user could not read
    /// it, and heph would take the container for one on another machine.
    #[test]
    fn every_user_may_read_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = new_file(dir.path(), "text").expect("write");
        let mode = file.as_file().metadata().expect("stat").permissions();
        assert_eq!(mode.mode() & 0o777, 0o644);
        let text = std::fs::read_to_string(file.path()).expect("read");
        assert_eq!(text, "text\n");
    }
}
