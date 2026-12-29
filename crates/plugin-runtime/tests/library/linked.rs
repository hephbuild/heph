//! The fixture's driver of `fixture/makes.rs` from its source, without a library around it.

use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunResponse};
use hplugin::driver::RunRequest;
use std::io::Write as _;
use std::path::{Path, PathBuf};

#[path = "../../fixture/makes.rs"]
mod makes;

pub(super) fn makes() -> Box<dyn ManagedDriver> {
    Box::new(makes::Makes {
        name: "makes",
        clocked: false,
    })
}

fn write(file: &Path, text: &str) {
    let opened = std::fs::File::options().append(true).open(file);
    let mut opened = opened.expect("the test's file");
    opened.write_all(text.as_bytes()).expect("the test's file");
}

mod run {
    use super::{Cancellable, ManagedRunResponse, PathBuf, RunRequest};

    pub(super) async fn captured(
        _: RunRequest<'_, '_>,
        _: Option<PathBuf>,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        anyhow::bail!("no target here runs a script")
    }
}
