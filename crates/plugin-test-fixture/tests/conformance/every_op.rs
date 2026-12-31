//! Checks that the scenarios use every op of the protocol, by the list that the generator writes. A new
//! op that no scenario uses fails the test here.

use crate::all_over;
use crate::link::Protocol;
use anyhow::{Context as _, ensure};
use plugin_abi::op::Listed;
use plugin_abi::protocol::ops::EVERY;
use plugin_abi::session::watch::crossed;
use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::OnceLock;
use tokio::runtime::Runtime;

/// The ops that heph never sends, so only a test can send them. heph's log filter never changes once a
/// plugin is loaded. `a_plugin_goes_by_the_newest_log_filter` of `plugin-runtime` sends this op to a
/// library.
const UNSENT: [&str; 1] = ["plugin.set_log_filter"];

/// An environment variable of a process that a scenario starts for itself. It names the directory where
/// that process writes the names of the ops that crossed in it.
const TELLS: &str = "HEPH_FIXTURE_CROSSED";

/// The directory of [`TELLS`], set once [`every_op_is_exercised`] runs in this process.
static TOLD: OnceLock<PathBuf> = OnceLock::new();

/// Sets [`TELLS`] for `test`, if this process has the directory.
pub fn is_to_tell(test: &mut tokio::process::Command) {
    if let Some(told) = TOLD.get() {
        test.env(TELLS, told);
    }
}

/// Writes the names of the ops that crossed in this process, if [`TELLS`] is set. Called at the end of
/// a scenario.
pub fn tell() -> anyhow::Result<()> {
    let Some(told) = std::env::var_os(TELLS) else {
        return Ok(());
    };
    let told = PathBuf::from(told).join(std::process::id().to_string());
    let crossed: Vec<_> = here().collect();
    match std::fs::write(told, crossed.join("\n")) {
        // `every_op_is_exercised` has ended and its directory is gone. Another test of the same
        // process started this one.
        Err(gone) if gone.kind() == ErrorKind::NotFound => Ok(()),
        written => written.context("the ops that crossed"),
    }
}

fn here() -> impl Iterator<Item = &'static str> {
    let crossed = EVERY.iter().filter(|op| crossed(op.id));
    crossed.map(|op| op.name)
}

/// Each op is sent, and its answer is read, between heph and a plugin that is loaded from a library.
#[test]
fn every_op_is_exercised() -> anyhow::Result<()> {
    let dir = hcore::fsutil::tempdir().context("a directory")?;
    let dir = TOLD.get_or_init(|| dir.path().to_owned());
    all_over(|number| Protocol { number }, Runtime::new)?;
    let mut crossed: BTreeSet<String> = here().map(ToOwned::to_owned).collect();
    for told in std::fs::read_dir(dir).context("what the other processes told")? {
        let told = std::fs::read_to_string(told?.path())?;
        crossed.extend(told.lines().map(ToOwned::to_owned));
    }
    let not = |op: &&Listed| !crossed.contains(op.name);
    let not: Vec<_> = EVERY.iter().filter(not).map(|op| op.name).collect();
    ensure!(
        not == UNSENT,
        "the scenarios have no answer of {not:?}, and heph never sends {UNSENT:?}"
    );
    Ok(())
}
