//! All ops of the protocol, by the list that the generator writes: a new op that no scenario uses is
//! red here.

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

/// What heph has no use for yet, so that only a test can send it: its log filter never changes once a
/// plugin is loaded. `a_plugin_goes_by_the_newest_log_filter` of `plugin-runtime` sends it to a library.
const UNSENT: [&str; 1] = ["plugin.set_log_filter"];

/// Set in a process that a scenario starts for itself: the directory where it leaves the names of the
/// ops that crossed in it.
const TELLS: &str = "HEPH_FIXTURE_CROSSED";

/// That directory, once the test below runs in this process.
static TOLD: OnceLock<PathBuf> = OnceLock::new();

/// `test` is such a process.
pub fn is_to_tell(test: &mut tokio::process::Command) {
    if let Some(told) = TOLD.get() {
        test.env(TELLS, told);
    }
}

/// Leaves them, at the end of a scenario, if this is one.
pub fn tell() -> anyhow::Result<()> {
    let Some(told) = std::env::var_os(TELLS) else {
        return Ok(());
    };
    let told = PathBuf::from(told).join(std::process::id().to_string());
    let crossed: Vec<_> = here().collect();
    match std::fs::write(told, crossed.join("\n")) {
        // The test below has ended, and another one of its process has started this one.
        Err(gone) if gone.kind() == ErrorKind::NotFound => Ok(()),
        written => written.context("the ops that crossed"),
    }
}

fn here() -> impl Iterator<Item = &'static str> {
    let crossed = EVERY.iter().filter(|op| crossed(op.id));
    crossed.map(|op| op.name)
}

/// Each is sent, and its answer read, between heph and a plugin out of a library.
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
