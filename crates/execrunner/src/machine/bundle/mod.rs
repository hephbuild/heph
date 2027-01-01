//! The file that the CA variables name: `<heph home>/machine/<sha256>.pem`.
//!
//! Tools read it as a list of certificates in PEM. A heph that starts with the
//! variables set also reads what the heph that wrote it noted there (see
//! [`super::inherit`]).
//!
//! [`format`] has the text of the file and [`store`] the files. Neither knows the
//! other, and [`Bundle`] joins them.

mod format;
mod store;

use super::OwnEnv;
use super::certs::CertSet;
use super::table::CA_VARS;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

pub use format::pem_of;
pub(crate) use store::{MACHINE_DIR, is_bundle_path, names_a_bundle, sweep};

/// For each variable that names the bundle, the value that heph itself had for it,
/// or `None` if it had none.
pub(crate) type Replaced = BTreeMap<String, Option<OsString>>;

/// What heph writes to a bundle.
#[derive(Debug)]
pub(crate) struct Bundle {
    pub(crate) replaced: Replaced,
    pub(crate) certs: CertSet,
    /// Those of `certs` that are a runner's.
    pub(crate) runner: CertSet,
}

/// What a heph inside heph needs of a bundle.
#[derive(Debug, PartialEq)]
pub(crate) struct Opened {
    pub(crate) replaced: Replaced,
    pub(crate) runner: CertSet,
}

impl Bundle {
    /// A bundle for the [`CA_VARS`] and the variables `copied`, in a heph with the
    /// environment `own`.
    pub(crate) fn new<'a>(
        own: &OwnEnv,
        copied: impl IntoIterator<Item = &'a str>,
        certs: CertSet,
        runner: CertSet,
    ) -> Self {
        let names = CA_VARS.iter().map(|v| v.name).chain(copied);
        Self {
            replaced: names
                .map(|name| (name.to_string(), own.get(OsStr::new(name)).cloned()))
                .collect(),
            certs,
            runner,
        }
    }

    /// Make sure that `dir` holds this bundle, and return its path.
    pub(crate) fn write(&self, dir: &Path) -> anyhow::Result<PathBuf> {
        store::ensure(dir, &format::write(self)?)
    }
}

/// Read the bundle at `path`. `None` if the file is not a bundle, or does not match
/// its hash.
///
/// Anybody can write a file that matches its hash, with any variable in it. So use
/// a value only for a variable that names this bundle.
pub(crate) fn open(path: &Path) -> Option<Opened> {
    format::read(&store::read(path)?)
}

/// Whether heph sets a variable called `name` to a bundle.
pub(crate) fn is_plain_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
