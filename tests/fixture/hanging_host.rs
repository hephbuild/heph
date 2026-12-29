//! A plugin whose guests hang while they start, each with a process, for `tool_plugin_hosts_cli.rs`,
//! which loads it as a real library. Cargo builds it as an example.
//!
//! On `hangs.opens` a guest hangs in `open`, and on `hangs.creates` in `create`. The process's id is
//! then in the file `pid` beside the guest's asset.

use plugin_sdk::anyhow::{self, Context as _};
use plugin_sdk::host::{
    Adapter, AdapterInfo, ComponentKind, Components, Guest, GuestFiles, RequiresError,
};
use plugin_sdk::relay::{GuestEnd, HephEnd, Relay, RelayInfo};
use plugin_sdk::{CreateCx, Plugin, PluginDef, async_trait, serde_json};
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};
use std::sync::Arc;

plugin_sdk::export!(PluginDef::new(build));

fn build(_: CreateCx) -> anyhow::Result<Plugin> {
    Ok(Plugin::new()
        .adapter(Arc::new(Hangs))
        .relay(Arc::new(Hangs)))
}

struct Hangs;

impl Adapter for Hangs {
    fn info(&self) -> AdapterInfo {
        let kinds = [ComponentKind::Functions];
        AdapterInfo::new("creates", &kinds, "nothing")
    }

    fn check_requires(&self, _: &str, _: &serde_json::Value) -> Result<(), RequiresError> {
        Ok(())
    }

    fn start(&self, guest: Guest) -> anyhow::Result<Components> {
        start_process(&guest.files)?;
        loop {
            std::thread::park();
        }
    }
}

#[async_trait]
impl Relay for Hangs {
    fn info(&self) -> RelayInfo {
        RelayInfo::new("opens", "nothing", &[])
    }

    fn check_requires(&self, _: &str, _: &serde_json::Value) -> Result<(), RequiresError> {
        Ok(())
    }

    async fn open(&self, guest: GuestFiles, _: HephEnd) -> anyhow::Result<GuestEnd> {
        start_process(&guest)?;
        std::future::pending().await
    }
}

/// Starts what would outlive heph, in a group of its own, and reports it to heph.
fn start_process(guest: &GuestFiles) -> anyhow::Result<()> {
    let asset = guest.assets().next().context("its asset")?;
    let mut process = Command::new("/bin/sleep");
    process.arg("600").process_group(0).stdin(Stdio::null());
    process.stdout(Stdio::null()).stderr(Stdio::null());
    let process = process.spawn().context("start a process")?;
    let pid = i32::try_from(process.id())?;
    hproc::process_supervisor::tracker().track(pid)?;
    // Written in one go for whoever polls.
    let part = asset.root().with_file_name("pid.part");
    std::fs::write(&part, pid.to_string()).context("write its id")?;
    std::fs::rename(&part, asset.root().with_file_name("pid")).context("name its id")
}
