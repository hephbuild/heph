//! `heph tool plugin list|pack|add|check`: the one command group for
//! plugins (D26). `heph tool plugins` is removed, with no alias (D46).

pub mod list;

use crate::tui::session::SessionSlot;
use clap::Subcommand;
use std::sync::Arc;

use crate::commands::GlobalOptions;
use crate::tui::LogSink;

#[derive(clap::Args)]
pub struct PluginArgs {
    #[command(subcommand)]
    pub command: PluginCommands,
}

#[derive(Subcommand)]
pub enum PluginCommands {
    /// List the loaded plugins, their components, hosts and assets
    ///
    /// Prints every registered plugin (builtins and the `plugins:` entries)
    /// with where it came from, then each provider, driver, function and exec
    /// runner it contributes, under the name a BUILD file uses: a driver as
    /// `driver = "<plugin>.<local>"`, a function as `heph.<plugin>.<fn>`. A
    /// manifest plugin also shows its version, each host it runs on, and each
    /// asset as start-up or lazy and fetched or not; a `local` plugin shows
    /// `local (live)`. A `host` line is a host the plugin provides, for others
    /// to run on.
    ///
    /// Example: `heph tool plugin list --json`
    List(list::Args),
}

impl PluginArgs {
    pub fn execute(
        &self,
        sink: LogSink,
        session: &Arc<SessionSlot>,
        global: &GlobalOptions,
    ) -> anyhow::Result<()> {
        match &self.command {
            PluginCommands::List(a) => list::execute(a, sink, session, global),
        }
    }
}
